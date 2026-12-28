//! Picks the fonts of the UI. The first of these that applies is used:
//!
//! 1. SF Pro from the directory in CATPLAY_UI_FONT_DIR. The build fails if it is incomplete.
//! 2. SF Pro from assets/fonts/override, which is not under version control. The build fails if that is incomplete too.
//! 3. Inter from assets/fonts.

use std::{
    env, fs,
    path::{Path, PathBuf},
};

const DIR_VARIABLE: &str = "CATPLAY_UI_FONT_DIR";
const WEIGHTS: [&str; 4] = ["Regular", "Medium", "Semibold", "Bold"];

struct Family {
    name: &'static str,
    file_prefix: &'static str,
}

const SF_PRO: Family = Family {
    name: "SF Pro",
    file_prefix: "SFPro",
};
const INTER: Family = Family {
    name: "Inter",
    file_prefix: "Inter",
};

impl Family {
    fn file(&self, dir: &Path, weight: &str) -> PathBuf {
        dir.join(format!("{}-{weight}.ttf", self.file_prefix))
    }

    fn missing_from(&self, dir: &Path) -> Vec<PathBuf> {
        WEIGHTS
            .iter()
            .map(|weight| self.file(dir, weight))
            .filter(|file| !file.is_file())
            .collect()
    }
}

/// Whoever provides fonts wants them to be used, so building with others instead would go unnoticed until it is on screen.
fn require_all(family: &Family, dir: &Path, how_to_avoid: &str) {
    let missing = family.missing_from(dir);
    assert!(missing.is_empty(), "These fonts are missing: {missing:?}. {how_to_avoid}");
}

fn select(assets: &Path) -> (Family, PathBuf) {
    if let Some(dir) = env::var_os(DIR_VARIABLE) {
        let dir = PathBuf::from(dir);
        require_all(&SF_PRO, &dir, &format!("Unset {DIR_VARIABLE} to build with {}.", INTER.name));
        return (SF_PRO, dir);
    }

    let dir = assets.join("override");
    if dir.exists() {
        require_all(&SF_PRO, &dir, &format!("Remove the directory to build with {}.", INTER.name));
        return (SF_PRO, dir);
    }
    (INTER, assets.into())
}

fn main() {
    let assets = Path::new(&env::var_os("CARGO_MANIFEST_DIR").unwrap()).join("assets/fonts");
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-env-changed={DIR_VARIABLE}");
    // Covers the override directory, also when it is added later
    println!("cargo::rerun-if-changed={}", assets.display());

    let (family, dir) = select(&assets);
    for weight in WEIGHTS {
        let file = family.file(&dir, weight);
        println!("cargo::rerun-if-changed={}", file.display());
        let font = fs::read(&file).unwrap_or_else(|err| panic!("Can't read {}: {err}", file.display()));
        fs::write(out.join(format!("ui-{}.ttf", weight.to_lowercase())), font).unwrap();
    }
    fs::write(
        out.join("ui_font_info.rs"),
        format!("pub const UI_FONT_FAMILY: &str = {:?};\n", family.name),
    )
    .unwrap();
}
