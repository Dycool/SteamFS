#![forbid(unsafe_code)]
fn main() -> anyhow::Result<()> {
    steamfs::start(false)
}
