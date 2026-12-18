#![forbid(unsafe_code)]
#![windows_subsystem = "windows"]
fn main() -> anyhow::Result<()> {
    steamfs::start(true)
}
