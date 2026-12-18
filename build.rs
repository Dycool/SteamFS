#![forbid(unsafe_code)]
use resvg::{tiny_skia, usvg};
use std::{env, fs, path::PathBuf};
fn main() {
    winfsp::build::winfsp_link_delayload();
    println!("cargo:rerun-if-changed=assets/steamfs.svg");
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let svg =
        usvg::Tree::from_data(include_bytes!("assets/steamfs.svg"), &Default::default()).unwrap();
    let mut icons = ico::IconDir::new(ico::ResourceType::Icon);
    for size in [16, 24, 32, 48, 64, 128, 256] {
        let mut surface = tiny_skia::Pixmap::new(size, size).unwrap();
        let scale = size as f32 / 256.;
        resvg::render(
            &svg,
            tiny_skia::Transform::from_scale(scale, scale),
            &mut surface.as_mut(),
        );
        let rgba: Vec<_> = surface
            .pixels()
            .iter()
            .flat_map(|p| {
                let c = p.demultiply();
                [c.red(), c.green(), c.blue(), c.alpha()]
            })
            .collect();
        if size == 256 {
            fs::write(out.join("icon.rgba"), &rgba).unwrap();
        }
        icons.add_entry(
            ico::IconDirEntry::encode(&ico::IconImage::from_rgba_data(size, size, rgba)).unwrap(),
        );
    }
    let path = out.join("steamfs.ico");
    icons.write(fs::File::create(&path).unwrap()).unwrap();
    winresource::WindowsResource::new()
        .set_icon(path.to_str().unwrap())
        .set("ProductName", "SteamFS")
        .set("FileDescription", "SteamFS • Virtual Steam drive")
        .compile()
        .unwrap();
}
