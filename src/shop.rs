//! 100% free Roblox Catalog browser for `ShopPage`.
//! Uses unauthenticated `https://` GET requests only (zero cookies, zero paywalls),
//! disk-caches 150x150 PNG thumbnails in `%LOCALAPPDATA%\Muttstrap\image-cache\shop\`,
//! and provides an offline sample fallback when network requests are unavailable.
use crate::links;
use crate::settings;
use crate::win;
use crate::{AppWindow, ShopItem, ShopState};
use serde::Deserialize;
use slint::{ComponentHandle, Image, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, VecModel};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// Generation counter so stale background fetches never overwrite a newer query/category.
static FETCH_GEN: AtomicU64 = AtomicU64::new(0);

/// Catalog category filter pills.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Category {
    All,
    FreeItems,
    Accessories,
    Clothing,
    Animations,
}

impl Category {
    pub fn from_label(label: &str) -> Self {
        match label.trim() {
            "Free Items" => Self::FreeItems,
            "Accessories" => Self::Accessories,
            "Clothing" => Self::Clothing,
            "Animations" => Self::Animations,
            _ => Self::All,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::FreeItems => "Free Items",
            Self::Accessories => "Accessories",
            Self::Clothing => "Clothing",
            Self::Animations => "Animations",
        }
    }

    /// Roblox Catalog v1 `Category` query value.
    pub fn api_category(self) -> u32 {
        match self {
            Self::All | Self::FreeItems => 1,
            Self::Accessories => 11,
            Self::Clothing => 3,
            Self::Animations => 12,
        }
    }
}

/// Roblox Catalog v1 `SortType` values for the three carousels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortType {
    Trending = 0,
    BestSelling = 2,
    Newest = 3,
}

/// One parsed Roblox catalog item (Asset or Bundle).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CatalogItem {
    pub id: u64,
    pub item_type: String, // "Asset" or "Bundle"
    pub name: String,
    pub creator_name: String,
    pub price: Option<u64>,
}

impl CatalogItem {
    pub fn subtitle(&self) -> String {
        let price_str = match self.price {
            None | Some(0) => "Free".to_owned(),
            Some(p) => format!("{p} R$"),
        };
        if self.creator_name.is_empty() {
            format!("{price_str} · Roblox")
        } else {
            format!("{price_str} · {}", self.creator_name)
        }
    }

    pub fn is_bundle(&self) -> bool {
        self.item_type.eq_ignore_ascii_case("Bundle")
    }
}

/// Builds the unauthenticated Roblox Catalog v1 search URL.
pub fn catalog_search_url(category: Category, sort: SortType, query: &str) -> String {
    let mut url = format!(
        "https://catalog.roblox.com/v1/search/items/details?Category={}&SortType={}&Limit=10",
        category.api_category(),
        sort as u32
    );
    if category == Category::FreeItems {
        url.push_str("&MaxPrice=0");
    }
    let q = query.trim();
    if !q.is_empty() {
        url.push_str("&Keyword=");
        url.push_str(&links::encode(q));
    }
    url
}

/// Builds the `https://www.roblox.com/catalog/{id}` or `/bundles/{id}` page URL for `VIEW ITEM`.
pub fn item_page_url(id: &str, item_type: &str) -> Option<String> {
    let trimmed = id.trim();
    let numeric: u64 = trimmed.parse().ok()?;
    if numeric == 0 {
        return None;
    }
    if item_type.eq_ignore_ascii_case("Bundle") {
        Some(format!("https://www.roblox.com/bundles/{numeric}"))
    } else {
        Some(format!("https://www.roblox.com/catalog/{numeric}"))
    }
}

/// Builds the batch thumbnail API URL for assets (`150x150` PNG).
pub fn asset_thumbnails_url(ids: &[u64]) -> Option<String> {
    if ids.is_empty() {
        return None;
    }
    let csv = ids.iter().map(u64::to_string).collect::<Vec<_>>().join(",");
    Some(format!(
        "https://thumbnails.roblox.com/v1/assets?assetIds={csv}&size=150x150&format=Png&isCircular=false"
    ))
}

/// Builds the batch thumbnail API URL for bundles (`150x150` PNG).
pub fn bundle_thumbnails_url(ids: &[u64]) -> Option<String> {
    if ids.is_empty() {
        return None;
    }
    let csv = ids.iter().map(u64::to_string).collect::<Vec<_>>().join(",");
    Some(format!(
        "https://thumbnails.roblox.com/v1/bundles/thumbnails?bundleIds={csv}&size=150x150&format=Png&isCircular=false"
    ))
}

#[derive(Deserialize)]
struct CatalogResponse {
    #[serde(default)]
    data: Vec<RawCatalogItem>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawCatalogItem {
    id: u64,
    #[serde(default)]
    item_type: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    creator_name: String,
    price: Option<u64>,
    lowest_price: Option<u64>,
}

/// Parses a Roblox Catalog v1 `/v1/search/items/details` JSON payload.
pub fn parse_catalog_json(json: &str) -> Result<Vec<CatalogItem>, String> {
    let resp: CatalogResponse = serde_json::from_str(json).map_err(|e| format!("catalog json: {e}"))?;
    Ok(resp
        .data
        .into_iter()
        .filter(|it| it.id > 0 && !it.name.trim().is_empty())
        .map(|it| CatalogItem {
            id: it.id,
            item_type: if it.item_type.is_empty() { "Asset".into() } else { it.item_type },
            name: it.name,
            creator_name: if it.creator_name.is_empty() { "Roblox".into() } else { it.creator_name },
            price: it.price.or(it.lowest_price),
        })
        .collect())
}

#[derive(Deserialize)]
struct ThumbResponse {
    #[serde(default)]
    data: Vec<RawThumbItem>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawThumbItem {
    target_id: u64,
    #[serde(default)]
    state: String,
    image_url: Option<String>,
}

/// Parses a Roblox Thumbnails v1 batch JSON payload into `(completed_urls, pending_ids)`.
pub fn parse_thumbnails_with_pending(json: &str) -> (HashMap<u64, String>, Vec<u64>) {
    let Ok(resp) = serde_json::from_str::<ThumbResponse>(json) else {
        return (HashMap::new(), Vec::new());
    };
    let mut completed = HashMap::new();
    let mut pending = Vec::new();
    for t in resp.data {
        if t.state.eq_ignore_ascii_case("Completed") {
            if let Some(url) = t.image_url {
                if url.starts_with("https://") {
                    completed.insert(t.target_id, url);
                }
            }
        } else if t.state.eq_ignore_ascii_case("Pending") && t.target_id > 0 {
            pending.push(t.target_id);
        }
    }
    (completed, pending)
}

/// Parses a Roblox Thumbnails v1 batch JSON payload into `(target_id -> image_url)`.
#[cfg(test)]
pub fn parse_thumbnails_json(json: &str) -> HashMap<u64, String> {
    parse_thumbnails_with_pending(json).0
}

/// Disk cache directory `%LOCALAPPDATA%\Muttstrap\image-cache\shop`.
pub fn cache_dir() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("USERPROFILE").map(|h| PathBuf::from(h).join("AppData").join("Local")))
        .unwrap_or_else(|| PathBuf::from("."))
        .join("Muttstrap")
        .join("image-cache")
        .join("shop")
}

fn cache_file_path(dir: &Path, is_bundle: bool, id: u64) -> PathBuf {
    let prefix = if is_bundle { "bundle" } else { "asset" };
    dir.join(format!("{prefix}_{id}.png"))
}

/// Neutral offline sample fallback rows (all real free Roblox catalog items).
pub fn offline_samples(category: Category, query: &str) -> (Vec<CatalogItem>, Vec<CatalogItem>, Vec<CatalogItem>) {
    let mk = |id: u64, item_type: &str, name: &str| CatalogItem {
        id,
        item_type: item_type.into(),
        name: name.into(),
        creator_name: "Roblox".into(),
        price: Some(0),
    };

    let trending = vec![
        mk(7699174, "Asset", "Silly Fun"),
        mk(311, "Bundle", "John"),
        mk(86487700, "Asset", "Man Face"),
        mk(7061509153, "Asset", "Knit Sweater - Black"),
        mk(4047554959, "Asset", "ROBLOX 'R' Baseball Cap"),
        mk(30331986, "Asset", "Orange Beanie with Black Hair"),
        mk(3360689775, "Asset", "Salute"),
        mk(451220849, "Asset", "True Blue Hair"),
        mk(173789324, "Asset", "Belle Of Belfast Long Red Hair"),
        mk(6984769289, "Asset", "Zip Hoodie"),
    ];
    let best_selling = vec![
        mk(451220849, "Asset", "True Blue Hair"),
        mk(30331986, "Asset", "Orange Beanie with Black Hair"),
        mk(311, "Bundle", "John"),
        mk(173789324, "Asset", "Belle Of Belfast Long Red Hair"),
        mk(1028826, "Asset", "Roblox Baseball Cap"),
        mk(589, "Bundle", "Junkbot"),
        mk(3360689775, "Asset", "Salute"),
        mk(338, "Bundle", "Knights of Redcliff: Paladin"),
        mk(3360686498, "Asset", "Tilt"),
        mk(451221329, "Asset", "Lilac Hair"),
    ];
    let newest = vec![
        mk(7061500001, "Asset", "Knit Beanie - White"),
        mk(63690008, "Asset", "Shadow Hair"),
        mk(376524487, "Asset", "Stadium Sunset"),
        mk(1028826, "Asset", "Grey Cap"),
        mk(4047554959, "Asset", "White Cap"),
        mk(62724852, "Asset", "Dark Messy Hair"),
        mk(48474313, "Asset", "Spiky Neon Hair"),
        mk(376526888, "Asset", "Green Spikes"),
        mk(376527115, "Asset", "Rainbow Spikes"),
        mk(6984769289, "Asset", "Night Hood"),
    ];

    let q = query.trim().to_ascii_lowercase();
    let filter_row = |items: Vec<CatalogItem>| -> Vec<CatalogItem> {
        items
            .into_iter()
            .filter(|it| {
                let cat_ok = match category {
                    Category::All | Category::FreeItems => true,
                    Category::Accessories => {
                        it.name.contains("Hair") || it.name.contains("Cap") || it.name.contains("Beanie") || it.name.contains("Spikes")
                    }
                    Category::Clothing => {
                        it.name.contains("Sweater") || it.name.contains("Hoodie") || it.name.contains("Hood")
                    }
                    Category::Animations => {
                        it.name.contains("Salute") || it.name.contains("Tilt") || it.item_type == "Bundle"
                    }
                };
                let q_ok = q.is_empty() || it.name.to_ascii_lowercase().contains(&q);
                cat_ok && q_ok
            })
            .collect()
    };

    (filter_row(trending), filter_row(best_selling), filter_row(newest))
}

fn to_slint_item(it: &CatalogItem, thumb: Option<Image>) -> ShopItem {
    let has_thumbnail = thumb.is_some();
    ShopItem {
        id: it.id.to_string().into(),
        item_type: it.item_type.clone().into(),
        name: it.name.clone().into(),
        subtitle: it.subtitle().into(),
        thumbnail: thumb.unwrap_or_default(),
        has_thumbnail,
    }
}

fn decode_image_to_rgba(bytes: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let img = image::load_from_memory(bytes).ok()?.to_rgba8();
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 {
        return None;
    }
    Some((w, h, img.into_raw()))
}

fn rgba_to_slint_image(w: u32, h: u32, rgba: &[u8]) -> Image {
    let buf = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(rgba, w, h);
    Image::from_rgba8(buf)
}

const SHOP_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Muttstrap/1.0";

fn http_agent() -> ureq::Agent {
    crate::http::build_agent(
        "https://catalog.roblox.com",
        SHOP_USER_AGENT,
        Duration::from_secs(6),
        Duration::from_secs(10),
    )
}

fn direct_http_agent() -> ureq::Agent {
    crate::http::build_direct_agent(SHOP_USER_AGENT, Duration::from_secs(6), Duration::from_secs(10))
}

fn get_with_fallback(agent: &ureq::Agent, url: &str) -> Result<ureq::Response, String> {
    match agent.get(url).call() {
        Ok(resp) => Ok(resp),
        Err(first_err) => direct_http_agent()
            .get(url)
            .call()
            .map_err(|second_err| format!("{first_err} (direct fallback: {second_err})")),
    }
}

fn fetch_row(agent: &ureq::Agent, category: Category, sort: SortType, query: &str) -> Result<Vec<CatalogItem>, String> {
    let url = catalog_search_url(category, sort, query);
    let body = get_with_fallback(agent, &url)
        .map_err(|e| format!("catalog GET failed: {e}"))?
        .into_string()
        .map_err(|e| format!("catalog read failed: {e}"))?;
    parse_catalog_json(&body)
}

fn load_cached_thumbnails(items: &[CatalogItem]) -> HashMap<(bool, u64), (u32, u32, Vec<u8>)> {
    let dir = cache_dir();
    let mut out = HashMap::new();
    for it in items {
        let key = (it.is_bundle(), it.id);
        if out.contains_key(&key) {
            continue;
        }
        let path = cache_file_path(&dir, it.is_bundle(), it.id);
        if let Ok(bytes) = std::fs::read(&path) {
            if let Some(decoded) = decode_image_to_rgba(&bytes) {
                out.insert(key, decoded);
            }
        }
    }
    out
}

/// Fetches decoded RGBA thumbnails for a slice of items, reading/writing disk cache first,
/// retrying `"Pending"` thumbnails up to 2x (500ms backoff), and supporting PNG/JPEG/WebP.
fn fetch_thumbnails(agent: &ureq::Agent, items: &[CatalogItem]) -> HashMap<(bool, u64), (u32, u32, Vec<u8>)> {
    let dir = cache_dir();
    let mut out = load_cached_thumbnails(items);
    let mut missing_assets = Vec::new();
    let mut missing_bundles = Vec::new();

    for it in items {
        let key = (it.is_bundle(), it.id);
        if out.contains_key(&key) {
            continue;
        }
        if it.is_bundle() {
            if !missing_bundles.contains(&it.id) {
                missing_bundles.push(it.id);
            }
        } else if !missing_assets.contains(&it.id) {
            missing_assets.push(it.id);
        }
    }

    let mut download_batch = |is_bundle: bool, mut ids: Vec<u64>| {
        for attempt in 0..3 {
            if ids.is_empty() {
                break;
            }
            if attempt > 0 {
                std::thread::sleep(Duration::from_millis(500));
            }
            let url_opt = if is_bundle {
                bundle_thumbnails_url(&ids)
            } else {
                asset_thumbnails_url(&ids)
            };
            let Some(url) = url_opt else { break };
            let resp = match get_with_fallback(agent, &url) {
                Ok(r) => r,
                Err(e) => {
                    crate::log::line("Shop", &format!("Thumbnail batch fetch failed: {e}"));
                    break;
                }
            };
            let Ok(body) = resp.into_string() else { break };
            let (completed, pending) = parse_thumbnails_with_pending(&body);
            for (id, img_url) in completed {
                let img_resp = match get_with_fallback(agent, &img_url) {
                    Ok(r) => r,
                    Err(e) => {
                        crate::log::line("Shop", &format!("Thumbnail image {id} fetch failed: {e}"));
                        continue;
                    }
                };
                let mut bytes = Vec::new();
                if std::io::Read::read_to_end(&mut img_resp.into_reader(), &mut bytes).is_err() {
                    continue;
                }
                if let Some(decoded) = decode_image_to_rgba(&bytes) {
                    let path = cache_file_path(&dir, is_bundle, id);
                    let _ = settings::write_atomic(&path, &bytes);
                    out.insert((is_bundle, id), decoded);
                } else {
                    crate::log::line("Shop", &format!("Could not decode thumbnail image for id {id} ({} bytes)", bytes.len()));
                }
            }
            ids = pending;
        }
    };

    download_batch(false, missing_assets);
    download_batch(true, missing_bundles);
    out
}

fn set_rows_in_ui(
    app: &AppWindow,
    trending: &[CatalogItem],
    best_selling: &[CatalogItem],
    newest: &[CatalogItem],
    thumbs: &HashMap<(bool, u64), (u32, u32, Vec<u8>)>,
    note: &str,
    loading: bool,
) {
    let mk_model = |items: &[CatalogItem]| -> ModelRc<ShopItem> {
        let rows: Vec<ShopItem> = items
            .iter()
            .map(|it| {
                let img = thumbs
                    .get(&(it.is_bundle(), it.id))
                    .map(|(w, h, rgba)| rgba_to_slint_image(*w, *h, rgba));
                to_slint_item(it, img)
            })
            .collect();
        ModelRc::from(Rc::new(VecModel::from(rows)))
    };

    let s = app.global::<ShopState>();
    s.set_trending(mk_model(trending));
    s.set_best_selling(mk_model(best_selling));
    s.set_newest(mk_model(newest));
    s.set_status_note(note.into());
    s.set_loading(loading);
}

fn trigger_fetch(weak: &slint::Weak<AppWindow>, category: Category, query: String) {
    let gen = FETCH_GEN.fetch_add(1, Ordering::SeqCst) + 1;
    if let Some(a) = weak.upgrade() {
        let s = a.global::<ShopState>();
        s.set_loading(true);
        s.set_status_note("Loading catalog...".into());
    }

    // Never hit the network during headless dev snapshots
    if std::env::var_os("MUTTSTRAP_DEV_SNAPSHOT").is_some() {
        let (tr, bs, nw) = offline_samples(category, &query);
        if let Some(a) = weak.upgrade() {
            set_rows_in_ui(&a, &tr, &bs, &nw, &HashMap::new(), "", false);
        }
        return;
    }

    let weak = weak.clone();
    std::thread::spawn(move || {
        let agent = http_agent();
        let tr = fetch_row(&agent, category, SortType::Trending, &query);
        let bs = fetch_row(&agent, category, SortType::BestSelling, &query);
        let nw = fetch_row(&agent, category, SortType::Newest, &query);

        let (trending, best_selling, newest, note) = match (tr, bs, nw) {
            (Ok(t), Ok(b), Ok(n)) => (t, b, n, String::new()),
            (t, b, n) => {
                let (ft, fb, fnw) = offline_samples(category, &query);
                let any_ok = t.is_ok() || b.is_ok() || n.is_ok();
                let note = if any_ok {
                    "Partial live catalog (some rows offline fallback)".to_owned()
                } else {
                    "Offline sample catalog — click Refresh when online".to_owned()
                };
                (t.unwrap_or(ft), b.unwrap_or(fb), n.unwrap_or(fnw), note)
            }
        };

        if FETCH_GEN.load(Ordering::SeqCst) != gen {
            return;
        }

        // First push catalog cards immediately so the UI is snappy
        let (t1, b1, n1, note1) = (trending.clone(), best_selling.clone(), newest.clone(), note.clone());
        let _ = weak.upgrade_in_event_loop(move |a| {
            if FETCH_GEN.load(Ordering::SeqCst) != gen {
                return;
            }
            set_rows_in_ui(&a, &t1, &b1, &n1, &HashMap::new(), &note1, false);
        });

        // Then fetch/load cached thumbnails in the background and update cards in place
        let mut all_items = Vec::with_capacity(trending.len() + best_selling.len() + newest.len());
        all_items.extend(trending.iter().cloned());
        all_items.extend(best_selling.iter().cloned());
        all_items.extend(newest.iter().cloned());

        let thumbs = fetch_thumbnails(&agent, &all_items);
        if thumbs.is_empty() || FETCH_GEN.load(Ordering::SeqCst) != gen {
            return;
        }

        let _ = weak.upgrade_in_event_loop(move |a| {
            if FETCH_GEN.load(Ordering::SeqCst) != gen {
                return;
            }
            let s = a.global::<ShopState>();
            let update_model = |model: ModelRc<ShopItem>| {
                for i in 0..model.row_count() {
                    if let Some(mut row) = model.row_data(i) {
                        if let Ok(id) = row.id.parse::<u64>() {
                            let is_bundle = row.item_type.eq_ignore_ascii_case("Bundle");
                            if let Some((w, h, rgba)) = thumbs.get(&(is_bundle, id)) {
                                row.thumbnail = rgba_to_slint_image(*w, *h, rgba);
                                row.has_thumbnail = true;
                                model.set_row_data(i, row);
                            }
                        }
                    }
                }
            };
            update_model(s.get_trending());
            update_model(s.get_best_selling());
            update_model(s.get_newest());
        });
    });
}

/// Wires `ShopState` callbacks, populates initial rows + disk-cached thumbnails, and kicks off
/// an automatic background catalog + thumbnail fetch on startup (skipped in tests & dev snapshots).
pub fn wire(app: &AppWindow) {
    let (tr, bs, nw) = offline_samples(Category::All, "");
    let mut initial_all = Vec::with_capacity(tr.len() + bs.len() + nw.len());
    initial_all.extend(tr.iter().cloned());
    initial_all.extend(bs.iter().cloned());
    initial_all.extend(nw.iter().cloned());
    let cached = if cfg!(test) {
        HashMap::new()
    } else {
        load_cached_thumbnails(&initial_all)
    };
    set_rows_in_ui(app, &tr, &bs, &nw, &cached, "", false);

    let s = app.global::<ShopState>();

    let weak = app.as_weak();
    s.on_refresh(move || {
        let Some(a) = weak.upgrade() else { return };
        let st = a.global::<ShopState>();
        let cat = Category::from_label(&st.get_category());
        let q = st.get_query().to_string();
        trigger_fetch(&weak, cat, q);
    });

    let weak = app.as_weak();
    s.on_select_category(move |label| {
        let Some(a) = weak.upgrade() else { return };
        let st = a.global::<ShopState>();
        let cat = Category::from_label(&label);
        st.set_category(cat.label().into());
        let q = st.get_query().to_string();
        trigger_fetch(&weak, cat, q);
    });

    let weak = app.as_weak();
    s.on_search_submitted(move |query| {
        let Some(a) = weak.upgrade() else { return };
        let st = a.global::<ShopState>();
        st.set_query(query.clone());
        let cat = Category::from_label(&st.get_category());
        trigger_fetch(&weak, cat, query.to_string());
    });

    s.on_view_item(|id, item_type| {
        if let Some(url) = item_page_url(&id, &item_type) {
            win::open_in_browser(&url);
        }
    });

    if !cfg!(test) && std::env::var_os("MUTTSTRAP_DEV_SNAPSHOT").is_none() {
        trigger_fetch(&app.as_weak(), Category::All, String::new());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_catalog_search_urls_with_category_and_encoded_query() {
        assert_eq!(
            catalog_search_url(Category::All, SortType::Trending, ""),
            "https://catalog.roblox.com/v1/search/items/details?Category=1&SortType=0&Limit=10"
        );
        assert_eq!(
            catalog_search_url(Category::FreeItems, SortType::BestSelling, "blue hair"),
            "https://catalog.roblox.com/v1/search/items/details?Category=1&SortType=2&Limit=10&MaxPrice=0&Keyword=blue%20hair"
        );
        assert_eq!(
            catalog_search_url(Category::Accessories, SortType::Newest, "hat & cap"),
            "https://catalog.roblox.com/v1/search/items/details?Category=11&SortType=3&Limit=10&Keyword=hat%20%26%20cap"
        );
        assert_eq!(
            catalog_search_url(Category::Clothing, SortType::Trending, ""),
            "https://catalog.roblox.com/v1/search/items/details?Category=3&SortType=0&Limit=10"
        );
        assert_eq!(
            catalog_search_url(Category::Animations, SortType::Trending, ""),
            "https://catalog.roblox.com/v1/search/items/details?Category=12&SortType=0&Limit=10"
        );
    }

    #[test]
    fn builds_asset_and_bundle_urls() {
        assert_eq!(
            item_page_url("451220849", "Asset").as_deref(),
            Some("https://www.roblox.com/catalog/451220849")
        );
        assert_eq!(
            item_page_url("311", "Bundle").as_deref(),
            Some("https://www.roblox.com/bundles/311")
        );
        assert_eq!(item_page_url("0", "Asset"), None);
        assert_eq!(item_page_url("abc", "Asset"), None);

        assert_eq!(
            asset_thumbnails_url(&[1, 2, 3]).as_deref(),
            Some("https://thumbnails.roblox.com/v1/assets?assetIds=1,2,3&size=150x150&format=Png&isCircular=false")
        );
        assert_eq!(
            bundle_thumbnails_url(&[311, 589]).as_deref(),
            Some("https://thumbnails.roblox.com/v1/bundles/thumbnails?bundleIds=311,589&size=150x150&format=Png&isCircular=false")
        );
        assert_eq!(asset_thumbnails_url(&[]), None);
    }

    #[test]
    fn parses_catalog_and_thumbnail_json() {
        let json = r#"{
            "data": [
                {"id": 451220849, "itemType": "Asset", "name": "True Blue Hair", "creatorName": "Roblox", "price": 0},
                {"id": 311, "itemType": "Bundle", "name": "John", "creatorName": "Roblox", "lowestPrice": 0},
                {"id": 0, "itemType": "Asset", "name": "Ignored"}
            ]
        }"#;
        let items = parse_catalog_json(json).unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].name, "True Blue Hair");
        assert_eq!(items[0].subtitle(), "Free · Roblox");
        assert!(!items[0].is_bundle());
        assert_eq!(items[1].id, 311);
        assert!(items[1].is_bundle());

        let thumb_json = r#"{
            "data": [
                {"targetId": 451220849, "state": "Completed", "imageUrl": "https://tr.rbxcdn.com/abc/150/150/Image/Png"},
                {"targetId": 999, "state": "Pending", "imageUrl": "https://tr.rbxcdn.com/pending.png"},
                {"targetId": 1000, "state": "Completed", "imageUrl": "http://insecure.example/x.png"}
            ]
        }"#;
        let (map, pending) = parse_thumbnails_with_pending(thumb_json);
        assert_eq!(map.len(), 1);
        assert_eq!(
            map.get(&451220849).map(String::as_str),
            Some("https://tr.rbxcdn.com/abc/150/150/Image/Png")
        );
        assert_eq!(pending, vec![999]);
        assert_eq!(parse_thumbnails_json(thumb_json), map);
    }

    #[test]
    fn decodes_jpeg_and_png_thumbnails() {
        use std::io::Cursor;
        let img = image::RgbaImage::from_pixel(4, 4, image::Rgba([30, 144, 255, 255]));
        let mut png_bytes = Vec::new();
        image::DynamicImage::ImageRgba8(img.clone())
            .write_to(&mut Cursor::new(&mut png_bytes), image::ImageFormat::Png)
            .unwrap();
        let (pw, ph, pdata) = decode_image_to_rgba(&png_bytes).expect("png decode");
        assert_eq!((pw, ph, pdata.len()), (4, 4, 64));

        let mut jpg_bytes = Vec::new();
        image::DynamicImage::ImageRgb8(image::DynamicImage::ImageRgba8(img).to_rgb8())
            .write_to(&mut Cursor::new(&mut jpg_bytes), image::ImageFormat::Jpeg)
            .unwrap();
        let (jw, jh, jdata) = decode_image_to_rgba(&jpg_bytes).expect("jpeg decode");
        assert_eq!((jw, jh, jdata.len()), (4, 4, 64));
    }
}
