fn main() {
    // Do NOT use `EmbedForSoftwareRenderer` here: that mode is for `no_std` MCUs and
    // only pre-bakes glyphs literally present in `.slint` files, causing dynamic runtime
    // CJK/Japanese/Cantonese text to render blank. Default compilation lets Slint's
    // SoftwareRenderer dynamically rasterize all Unicode glyphs via Windows system fonts.
    slint_build::compile("../../ui/app_ui.slint").expect("Failed to compile Slint UI files");
}
