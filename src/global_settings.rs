//! Global page <-> Roblox's `%LOCALAPPDATA%\Roblox\GlobalBasicSettings_13.xml`.
//! Only the known elements are edited, in place;
//! every other byte of the file is kept. The file is never created and never written if it does not parse.
use crate::settings::{self, Settings};
use crate::{win, AppWindow, GbsPrefs};
use roxmltree::{Document, Node};
use slint::ComponentHandle;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::{fs, io};

/// One setting in the file: (element tag, `name` attribute).
type Key = (&'static str, &'static str);
const FRAMERATE_CAP: Key = ("int", "FramerateCap");
const QUALITY: Key = ("token", "SavedQualityLevel");
const MAX_QUALITY: Key = ("bool", "MaxQualityEnabled");
const QUALITY_LEVEL: Key = ("int", "GraphicsQualityLevel");
const MOUSE: Key = ("float", "MouseSensitivity");
const TRANSPARENCY: Key = ("float", "PreferredTransparency");
const REDUCED_MOTION: Key = ("bool", "ReducedMotion");
const FONT_SIZE: Key = ("token", "PreferredTextSize");

/// Font Size combo labels; PreferredTextSize = index + 1 (Roblox enum: Medium=1 default, Large, Larger, Largest).
const FONT_SIZES: [&str; 4] = ["Default", "Large", "Larger", "Largest"];
const QUALITY_RANGE: (i32, i32) = (1, 10);
const QUALITY_LEVEL_RANGE: (i32, i32) = (1, 21);
/// Transparency 0.0..1.0 (Roblox: 1 = default, 0 = opaque), kept in tenths so comparisons are exact.
const TRANSPARENCY_TENTHS_MAX: i32 = 10;
const BOM: &[u8] = b"\xEF\xBB\xBF";

/// What the page showed right after the last load or save. Save writes only rows that differ from it,
/// so a value Roblox changed meanwhile, or one the sliders can't show (quality 0 = Automatic), is kept.
static SHOWN: Mutex<Option<Page>> = Mutex::new(None);

pub fn path() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("Roblox").join("GlobalBasicSettings_13.xml"))
}

/// Fills the Global page from the file at startup.
pub fn wire(app: &AppWindow, _store: &Arc<Settings>) {
    let shown = match path() {
        Some(p) => load(app, &p),
        None => read_page(app),
    };
    *SHOWN.lock().unwrap() = Some(shown);
}

/// Footer Save: writes changed rows plus `FramerateCap` (from the FPS limit setting).
/// False when the file exists but could not be updated.
pub fn save(app: &AppWindow, store: &Settings) -> bool {
    if !cfg!(test) {
        let ffm_st = crate::ffm_bridge::status(store);
        if crate::ffm_bridge::should_yield_gbs(store, &ffm_st) {
            crate::log::line("Global", "Yielding GlobalBasicSettings_13.xml to FFM FPS unlocker.");
            return true;
        }
    }
    let Some(p) = path() else { return true };
    let mut shown = SHOWN.lock().unwrap();
    let before = shown.clone().unwrap_or_else(|| read_page(app));
    // 0 = never chosen: keep the FPS cap the player set inside Roblox
    match save_page(app, &p, &before, settings::fps_limit_chosen(store).unwrap_or(0)) {
        Ok(now) => {
            *shown = Some(now);
            true
        }
        Err(e) => {
            eprintln!("{} not saved: {e}", p.display());
            false
        }
    }
}

/// The page's values, as compared between load and save.
#[derive(Clone, Debug, PartialEq)]
struct Page {
    read_only: bool,
    quality: i32,
    max_quality: bool,
    quality_level: i32,
    transparency_tenths: i32,
    reduced_motion: bool,
    font_size: String,
    mouse: String,
}

fn read_page(app: &AppWindow) -> Page {
    let p = app.global::<GbsPrefs>();
    Page {
        read_only: p.get_read_only(),
        quality: p.get_graphics_quality(),
        max_quality: p.get_max_quality(),
        quality_level: p.get_graphics_quality_level(),
        transparency_tenths: (p.get_transparency() * 10.0).round() as i32,
        reduced_motion: p.get_reduced_motion(),
        font_size: p.get_font_size().into(),
        mouse: p.get_mouse_sensitivity().into(),
    }
}

/// Sets every row the file has a usable value for (others keep their current value) and returns the page.
fn load(app: &AppWindow, path: &Path) -> Page {
    let Ok((_, xml)) = read_xml(path) else { return read_page(app) };
    let Ok(doc) = Document::parse(&xml) else { return read_page(app) };
    let p = app.global::<GbsPrefs>();
    p.set_read_only(fs::metadata(path).is_ok_and(|m| m.permissions().readonly()));
    let Some(props) = properties(&doc) else { return read_page(app) };
    let get = |k: Key| get(props, k);
    let int = |k: Key| get(k)?.parse::<i32>().ok();
    let boolean = |k: Key| match get(k)?.to_ascii_lowercase().as_str() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    };
    if let Some(v) = int(QUALITY) {
        p.set_graphics_quality(v.clamp(QUALITY_RANGE.0, QUALITY_RANGE.1));
    }
    if let Some(v) = boolean(MAX_QUALITY) {
        p.set_max_quality(v);
    }
    if let Some(v) = int(QUALITY_LEVEL) {
        p.set_graphics_quality_level(v.clamp(QUALITY_LEVEL_RANGE.0, QUALITY_LEVEL_RANGE.1));
    }
    if let Some(v) = get(TRANSPARENCY).and_then(|s| s.parse::<f32>().ok()).filter(|v| v.is_finite()) {
        p.set_transparency(((v * 10.0).round() as i32).clamp(0, TRANSPARENCY_TENTHS_MAX) as f32 / 10.0);
    }
    if let Some(v) = boolean(REDUCED_MOTION) {
        p.set_reduced_motion(v);
    }
    // only 1..4 map to FONT_SIZES
    if let Some(label) = int(FONT_SIZE).and_then(|v| FONT_SIZES.get(usize::try_from(v).ok()?.checked_sub(1)?)) {
        p.set_font_size((*label).into());
    }
    // the raw text is shown so 0.200000003 is not rounded
    if let Some(v) = get(MOUSE).filter(|s| !s.is_empty()) {
        p.set_mouse_sensitivity(v.into());
    }
    read_page(app)
}

/// Writes the rows that changed since `before`; returns the page as now saved.
fn save_page(app: &AppWindow, path: &Path, before: &Page, fps: i32) -> io::Result<Page> {
    let now = read_page(app);
    save_file(path, &edits(before, &now, fps), now.read_only)?;
    Ok(now)
}

fn edits(before: &Page, now: &Page, fps: i32) -> Vec<(Key, String)> {
    let mut out = if fps > 0 { vec![(FRAMERATE_CAP, fps.to_string())] } else { Vec::new() };
    let mut changed = |differs: bool, key: Key, value: Option<String>| {
        if let Some(v) = value.filter(|_| differs) {
            out.push((key, v));
        }
    };
    changed(now.quality != before.quality, QUALITY, Some(now.quality.to_string()));
    changed(now.max_quality != before.max_quality, MAX_QUALITY, Some(now.max_quality.to_string()));
    changed(now.quality_level != before.quality_level, QUALITY_LEVEL, Some(now.quality_level.to_string()));
    let tenths = now.transparency_tenths.clamp(0, TRANSPARENCY_TENTHS_MAX);
    changed(now.transparency_tenths != before.transparency_tenths, TRANSPARENCY, Some((f64::from(tenths) / 10.0).to_string()));
    changed(now.reduced_motion != before.reduced_motion, REDUCED_MOTION, Some(now.reduced_motion.to_string()));
    let font = FONT_SIZES.iter().position(|l| *l == now.font_size).map(|i| (i + 1).to_string());
    changed(now.font_size != before.font_size, FONT_SIZE, font);
    // text that is not a number is skipped silently, as in Masterstrap
    let mouse = now.mouse.trim().parse::<f64>().ok().filter(|v| v.is_finite()).map(|v| v.to_string());
    changed(now.mouse != before.mouse, MOUSE, mouse);
    out
}

/// Offline self-check helper: applies `FramerateCap` and `SavedQualityLevel` edits to a temp GBS XML file.
pub(crate) fn update_file_for_self_check(path: &Path, fps: i32, quality: i32, read_only: bool) -> io::Result<()> {
    save_file(path, &[(FRAMERATE_CAP, fps.to_string()), (QUALITY, quality.to_string())], read_only)
}

/// RAII guard that guarantees the read-only attribute on `GlobalBasicSettings_13.xml` is always
/// restored on drop, even if atomic write or backup fails mid-operation.
pub(crate) struct ReadOnlyGuard<'a> {
    path: &'a Path,
    restore_ro: bool,
    disarmed: bool,
}

impl<'a> ReadOnlyGuard<'a> {
    pub(crate) fn clear_for_write(path: &'a Path, restore_ro: bool) -> io::Result<Self> {
        win::set_read_only(path, false)?;
        Ok(Self {
            path,
            restore_ro,
            disarmed: false,
        })
    }

    pub(crate) fn finish(mut self) -> io::Result<()> {
        self.disarmed = true;
        win::set_read_only(self.path, self.restore_ro)
    }
}

impl Drop for ReadOnlyGuard<'_> {
    fn drop(&mut self) {
        if !self.disarmed {
            let _ = win::set_read_only(self.path, self.restore_ro);
        }
    }
}

/// Applies `edits` and sets the read-only bit to `read_only`. A missing file is left missing.
fn save_file(path: &Path, edits: &[(Key, String)], read_only: bool) -> io::Result<()> {
    let (bom, text) = match read_xml(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        r => r?,
    };
    let mut out = text.clone();
    for (key, value) in edits {
        out = set(&out, *key, value).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    }
    if out == text {
        return win::set_read_only(path, read_only);
    }
    // one-time copy of Roblox's original, in case an edit ever goes wrong
    let backup = PathBuf::from(format!("{}.muttstrap.bak", path.display()));
    if !backup.exists() {
        fs::copy(path, &backup)?;
    }
    // a read-only target can't be replaced, so clear the bit behind an RAII guard that restores it even on error
    let ro_guard = ReadOnlyGuard::clear_for_write(path, read_only)?;
    settings::write_atomic(path, &[if bom { BOM } else { b"" }, out.as_bytes()].concat())?;
    ro_guard.finish()
}

/// (had a BOM, text without it). Not UTF-8 is an error so it is never rewritten.
fn read_xml(path: &Path) -> io::Result<(bool, String)> {
    let bytes = fs::read(path)?;
    let body = bytes.strip_prefix(BOM);
    let text = String::from_utf8(body.unwrap_or(&bytes).to_vec()).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    Ok((body.is_some(), text))
}

/// `<Properties>` of the first `<Item class="UserGameSettings">`.
fn properties<'a, 'i>(doc: &'a Document<'i>) -> Option<Node<'a, 'i>> {
    doc.descendants()
        .find(|n| n.has_tag_name("Item") && n.attribute("class") == Some("UserGameSettings"))?
        .children()
        .find(|n| n.has_tag_name("Properties"))
}

fn element<'a, 'i>(props: Node<'a, 'i>, (tag, name): Key) -> Option<Node<'a, 'i>> {
    props.children().find(|n| n.has_tag_name(tag) && n.attribute("name") == Some(name))
}

fn get<'a>(props: Node<'a, '_>, key: Key) -> Option<&'a str> {
    element(props, key)?.text().map(str::trim)
}

/// Returns `xml` with `key`'s text replaced by `value`, or the element appended as the last property.
/// No `UserGameSettings` properties: unchanged. Err: not XML, or not a plain value.
fn set(xml: &str, key: Key, value: &str) -> Result<String, String> {
    // numbers and true/false only, so nothing ever needs escaping
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_alphanumeric() || b"+-.".contains(&b)) {
        return Err(format!("refusing to write {value:?}"));
    }
    let doc = Document::parse(xml).map_err(|e| e.to_string())?;
    let Some(props) = properties(&doc) else { return Ok(xml.to_owned()) };
    let (tag, name) = key;
    let whole = format!("<{tag} name=\"{name}\">{value}</{tag}>");
    let (range, insert) = if let Some(el) = element(props, key) {
        if el.children().any(|c| c.is_element()) {
            return Err(format!("{name} is not a plain value"));
        }
        match el.children().find(|c| c.is_text()) {
            Some(text) => (text.range(), value.to_owned()),
            None => (el.range(), whole), // <int name="X"/> or <int name="X"></int>
        }
    } else if let Some(last) = props.children().rev().find(|c| c.is_element()) {
        // copy the line break + indentation that precedes the last property
        let gap = last.prev_sibling().filter(|n| n.is_text()).map_or("", |n| &xml[n.range()]);
        let gap = if gap.trim().is_empty() { gap } else { "" };
        let end = last.range().end;
        (end..end, format!("{gap}{whole}"))
    } else {
        const CLOSE: &str = "</Properties>";
        let end = props.range().end;
        if !xml[..end].ends_with(CLOSE) {
            return Ok(xml.to_owned()); // <Properties/>: nowhere to add it
        }
        (end - CLOSE.len()..end - CLOSE.len(), whole)
    };
    Ok(format!("{}{}{}", &xml[..range.start], insert, &xml[range.end..]))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "<roblox xmlns:xmime=\"http://www.w3.org/2005/05/xmlmime\" version=\"4\">\r\n\
\t<External>null</External>\r\n\
\t<Item class=\"UserGameSettings\" referent=\"RBX0\">\r\n\
\t\t<Properties>\r\n\
\t\t\t<token name=\"SavedQualityLevel\">0</token>\r\n\
\t\t\t<!-- comment kept -->\r\n\
\t\t\t<int name=\"FramerateCap\">60</int>\r\n\
\t\t\t<float name=\"MouseSensitivity\">0.200000003</float>\r\n\
\t\t\t<bool name=\"ReducedMotion\">False</bool>\r\n\
\t\t\t<Vector2 name=\"Pos\">\r\n\t\t\t\t<X>1</X>\r\n\t\t\t\t<Y>2</Y>\r\n\t\t\t</Vector2>\r\n\
\t\t\t<string name=\"Note\">a &amp; b</string>\r\n\
\t\t</Properties>\r\n\
\t</Item>\r\n\
</roblox>";

    fn tmp(name: &str, body: &[u8]) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("muttstrap-gbs-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join("GlobalBasicSettings_13.xml");
        fs::write(&p, body).unwrap();
        p
    }

    fn cleanup(p: &Path) {
        let _ = win::set_read_only(p, false);
        let _ = fs::remove_dir_all(p.parent().unwrap());
    }

    #[test]
    fn replaces_text_and_keeps_every_other_byte() {
        let out = set(SAMPLE, FRAMERATE_CAP, "240").unwrap();
        assert_eq!(out, SAMPLE.replace(">60</int>", ">240</int>"));
        let out = set(&out, REDUCED_MOTION, "true").unwrap();
        assert_eq!(out, SAMPLE.replace(">60</int>", ">240</int>").replace(">False</bool>", ">true</bool>"));
    }

    #[test]
    fn appends_missing_element_with_indentation() {
        let out = set(SAMPLE, FONT_SIZE, "3").unwrap();
        let note = "<string name=\"Note\">a &amp; b</string>";
        assert_eq!(out, SAMPLE.replace(note, &format!("{note}\r\n\t\t\t<token name=\"PreferredTextSize\">3</token>")));
        let doc = Document::parse(&out).unwrap();
        assert_eq!(get(properties(&doc).unwrap(), FONT_SIZE), Some("3"));
    }

    #[test]
    fn empty_elements_and_empty_properties() {
        let xml = "<roblox><Item class=\"UserGameSettings\"><Properties><int name=\"FramerateCap\"/></Properties></Item></roblox>";
        assert_eq!(
            set(xml, FRAMERATE_CAP, "60").unwrap(),
            "<roblox><Item class=\"UserGameSettings\"><Properties><int name=\"FramerateCap\">60</int></Properties></Item></roblox>"
        );
        let xml = "<roblox><Item class=\"UserGameSettings\"><Properties></Properties></Item></roblox>";
        assert_eq!(
            set(xml, MAX_QUALITY, "true").unwrap(),
            "<roblox><Item class=\"UserGameSettings\"><Properties><bool name=\"MaxQualityEnabled\">true</bool></Properties></Item></roblox>"
        );
    }

    #[test]
    fn refuses_bad_input() {
        assert!(set("<roblox><Item", FRAMERATE_CAP, "60").is_err(), "not XML");
        assert!(set(SAMPLE, FRAMERATE_CAP, "<x/>").is_err(), "value needing escapes");
        assert!(set(SAMPLE, ("Vector2", "Pos"), "1").is_err(), "nested element");
        let other = "<roblox><Item class=\"Other\"><Properties/></Item></roblox>";
        assert_eq!(set(other, FRAMERATE_CAP, "60").unwrap(), other, "no UserGameSettings: skipped");
    }

    #[test]
    fn save_file_rules() {
        // missing file: never created
        let p = tmp("missing", b"");
        fs::remove_file(&p).unwrap();
        save_file(&p, &[(FRAMERATE_CAP, "60".into())], true).unwrap();
        assert!(!p.exists());
        cleanup(&p);

        // broken file: error, untouched
        let p = tmp("broken", b"<roblox><Item");
        assert!(save_file(&p, &[(FRAMERATE_CAP, "60".into())], false).is_err());
        assert_eq!(fs::read(&p).unwrap(), b"<roblox><Item");
        cleanup(&p);

        // read-only file with a BOM: edited, BOM kept, backup made, RO bit follows the toggle
        let p = tmp("ro", &[BOM, SAMPLE.as_bytes()].concat());
        win::set_read_only(&p, true).unwrap();
        save_file(&p, &[(FRAMERATE_CAP, "144".into())], true).unwrap();
        assert_eq!(fs::read(&p).unwrap(), [BOM, SAMPLE.replace(">60<", ">144<").as_bytes()].concat());
        assert!(fs::metadata(&p).unwrap().permissions().readonly());
        assert_eq!(fs::read(format!("{}.muttstrap.bak", p.display())).unwrap(), [BOM, SAMPLE.as_bytes()].concat());
        // no edits: content untouched, only the bit changes
        save_file(&p, &[(FRAMERATE_CAP, "144".into())], false).unwrap();
        assert!(!fs::metadata(&p).unwrap().permissions().readonly());
        cleanup(&p);
    }

    #[test]
    fn page_roundtrip_writes_only_changed_rows() {
        i_slint_backend_testing::init_no_event_loop();
        let app = AppWindow::new().unwrap();
        let p = tmp("page", SAMPLE.as_bytes());
        let g = app.global::<GbsPrefs>();
        let before = load(&app, &p);
        assert_eq!(g.get_graphics_quality(), 1, "0 (Automatic) clamps into the slider range");
        assert_eq!(g.get_mouse_sensitivity(), "0.200000003");
        assert!(!g.get_reduced_motion(), "False parses case-insensitively");
        assert!(g.get_max_quality(), "missing element keeps the default");
        assert!(!g.get_read_only());

        // nothing touched, FPS unchanged: file stays byte-identical (quality 0 is not rewritten)
        save_page(&app, &p, &before, 60).unwrap();
        assert_eq!(fs::read_to_string(&p).unwrap(), SAMPLE);

        g.set_transparency(0.3);
        g.set_font_size("Largest".into());
        g.set_mouse_sensitivity("abc".into());
        g.set_read_only(true);
        let after = save_page(&app, &p, &before, 3000).unwrap();
        let xml = fs::read_to_string(&p).unwrap();
        let doc = Document::parse(&xml).unwrap();
        let props = properties(&doc).unwrap();
        assert_eq!(get(props, FRAMERATE_CAP), Some("3000"));
        assert_eq!(get(props, TRANSPARENCY), Some("0.3"));
        assert_eq!(get(props, FONT_SIZE), Some("4"));
        assert_eq!(get(props, MOUSE), Some("0.200000003"), "unparsable text is skipped");
        assert_eq!(get(props, QUALITY), Some("0"));
        assert!(xml.contains("<!-- comment kept -->") && xml.contains("a &amp; b"));
        assert!(fs::metadata(&p).unwrap().permissions().readonly());

        // a fresh load shows what was saved
        let app2 = AppWindow::new().unwrap();
        let reloaded = load(&app2, &p);
        assert_eq!(reloaded.font_size, "Largest");
        assert_eq!(reloaded.transparency_tenths, 3);
        assert!(reloaded.read_only);
        assert_eq!(after.font_size, reloaded.font_size);
        cleanup(&p);
    }
}
