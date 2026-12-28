fn main() {
    println!("cargo:rerun-if-changed=assets/AppIcon.ico");

    #[cfg(windows)]
    {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/AppIcon.ico");
        res.set("ProductName", "SoraotoSoundServer");
        res.set("FileDescription", "Soraoto Sound Server");
        res.set("OriginalFilename", "SoraotoSoundServer.exe");
        res.compile().expect("failed to compile Windows resource");
    }
}
