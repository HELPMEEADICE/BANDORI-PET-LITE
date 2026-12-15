//! Stable config keys distinguish the two Maya and Rui packages, including in caches.
use std::path::{Path, PathBuf};

pub const REVUE_DIR: &str = "revue_starlight_models";
const PACKS: &[(&str, &str)] = &[
    ("rs_101", "karen"),
    ("rs_102", "hikari"),
    ("rs_103", "mahiru"),
    ("rs_104", "claudine"),
    ("rs_105", "maya"),
    ("rs_106", "junna"),
    ("rs_107", "nana"),
    ("rs_108", "futaba"),
    ("rs_109", "kaoruko"),
    ("rs_201", "tamao"),
    ("rs_202", "ichie"),
    ("rs_203", "fumi"),
    ("rs_204", "rui"),
    ("rs_205", "yuyuko"),
    ("rs_301", "aruru"),
    ("rs_302", "misora"),
    ("rs_303", "lalafin"),
    ("rs_304", "tsukasa"),
    ("rs_305", "shizuha"),
    ("rs_401", "akira"),
    ("rs_402", "michiru"),
    ("rs_403", "meifan"),
    ("rs_404", "shiori"),
    ("rs_405", "yachiyo"),
    ("rs_406", "stella"),
    ("rs_407", "shiro"),
    ("rs_408", "ryoko"),
    ("rs_409", "minku"),
    ("rs_410", "kuina"),
    ("rs_501", "koharu"),
    ("rs_502", "suzu"),
    ("rs_503", "hisame"),
];

pub fn revue_name(key: &str) -> Option<&'static str> {
    PACKS
        .iter()
        .find(|(id, _)| *id == key)
        .map(|(_, name)| *name)
}

pub fn is_revue(key: &str) -> bool {
    revue_name(key).is_some()
}

pub fn revue_key(stem: &str) -> Option<&'static str> {
    PACKS
        .iter()
        .find(|(_, name)| *name == stem)
        .map(|(id, _)| *id)
}

pub fn archive_key(path: &Path) -> Option<&str> {
    let stem = path.file_stem()?.to_str()?;
    if path.parent()?.ends_with(REVUE_DIR) {
        revue_key(stem)
    } else {
        (!is_revue(stem)).then_some(stem)
    }
}

pub fn models_dir(base: &Path, revue: bool) -> PathBuf {
    if revue {
        base.with_file_name(REVUE_DIR)
    } else {
        base.to_owned()
    }
}
