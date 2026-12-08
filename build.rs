fn main() {
    let config = slint_build::CompilerConfiguration::new()
        .with_style("fluent".into());
    slint_build::compile_with_config("ui/appwindow.slint", config)
        .expect("Failed to compile Slint UI");

    #[cfg(windows)]
    {
        println!("cargo:rerun-if-changed=icons/icon.ico");
        let mut res = winresource::WindowsResource::new();
        res.set_icon("icons/icon.ico");
        res.set_icon_with_id("icons/icon.ico", "tray-default");
        res.compile().expect("Failed to compile Windows resources");
    }
}
