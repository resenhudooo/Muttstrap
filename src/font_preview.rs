//! Font picker previews: registers a font file with Slint once and returns its family name,
//! so the picker can draw each choice in its own font (also fonts the user adds later).

use slint::fontique_011::fontique;
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

thread_local! {
    static FAMILIES: RefCell<HashMap<PathBuf, Option<String>>> = RefCell::new(HashMap::new());
}

/// Family name Slint can draw `path` with; None when the file is not a usable font.
/// UI thread only (Slint's font collection lives there).
pub fn family_of(path: &Path) -> Option<String> {
    FAMILIES.with(|cache| cache.borrow_mut().entry(path.to_path_buf()).or_insert_with(|| register(path)).clone())
}

fn register(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    let mut collection = slint::fontique_011::shared_collection();
    let fonts = collection.register_fonts(fontique::Blob::new(Arc::new(bytes)), None);
    let (id, _) = fonts.first()?;
    collection.family_name(*id).map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_family_name_and_rejects_non_fonts() {
        i_slint_backend_testing::init_no_event_loop();
        let arial = PathBuf::from(std::env::var_os("WINDIR").unwrap_or_default()).join("Fonts").join("arial.ttf");
        if arial.is_file() {
            assert_eq!(family_of(&arial).as_deref(), Some("Arial"));
        }
        let junk = std::env::temp_dir().join(format!("muttstrap-not-a-font-{}.ttf", std::process::id()));
        std::fs::write(&junk, b"not a font").unwrap();
        assert_eq!(family_of(&junk), None);
        std::fs::remove_file(&junk).ok();
    }
}
