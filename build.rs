fn main() {
    if std::env::var_os("CARGO_FEATURE_UI").is_some() {
        let config = slint_build::CompilerConfiguration::new().with_style("fluent-dark".into());
        slint_build::compile_with_config("ui/app.slint", config).expect("Slint build failed");
    }

    // Windows: give lowkey.exe and lowkeyd.exe the app icon in Explorer and the tray.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        embed_resource::compile("ui/app.rc", embed_resource::NONE).manifest_optional().unwrap();
    }
}
