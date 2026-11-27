fn main() {
    #[cfg(target_os = "windows")]
    {
        println!("cargo:rerun-if-changed=assets/shan-gui.rc");
        let _ = embed_resource::compile("assets/shan-gui.rc", embed_resource::NONE);
    }
}
