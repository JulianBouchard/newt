//! The `newt` binary: the server run from server.toml, with no mods built
//! in. A newt with mods is the same line with `.with(...)` for each, which
//! `newt build` writes and builds.

#[global_allocator]
static ALLOCATOR: newt::Allocator = newt::Allocator;

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.split_first() {
        Some((command, rest)) if command == "build" => return newt::build::run(rest),
        Some((command, rest)) if command == "loadout" => return newt::loadout::run(rest),
        _ => {}
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    match args.split_first() {
        Some((command, rest)) if command == "chat" => runtime.block_on(newt::chat::run(rest)),
        Some((command, rest)) if command == "eval" => runtime.block_on(newt::eval::run(rest)),
        _ => runtime.block_on(async { newt::app::Newt::from_env()?.serve().await }),
    }
}
