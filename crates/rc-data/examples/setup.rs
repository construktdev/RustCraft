//! Creates the data file without the server: `cargo run -p rc-data --example setup -- 26.3
//! data/26.3.rcdata`
use std::path::Path;

fn main() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [version, target] = args.as_slice() else { return Err("Usage: setup <version> <target file>".into()) };
    let options = rc_data::setup::Options { version: version.clone(), ..Default::default() };
    let raw = rc_data::setup::run(&options, &mut |line| println!("{line}"))?;
    rc_data::save(&raw, Path::new(target))?;
    println!("{} blocks, {} items, {} recipes -> {target}", raw.blocks.len(), raw.items.len(), raw.recipes.len());
    Ok(())
}
