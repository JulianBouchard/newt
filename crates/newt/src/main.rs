//! The `newt` binary: the server run from server.toml, with no mods built
//! in. A newt with mods is the same line with `.with(...)` for each, which
//! `newt build` writes and builds.

#[global_allocator]
static ALLOCATOR: newt::Allocator = newt::Allocator;

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|command| command == "build") {
        return newt::build::run(&args[1..]);
    }
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(async { newt::app::Newt::from_env()?.serve().await })
}
