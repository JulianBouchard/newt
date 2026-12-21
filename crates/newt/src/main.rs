//! The `newt` binary: the server run from server.toml, with no mods built
//! in. A newt with mods is the same line with `.with(...)` for each.

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    newt::app::Newt::from_env()?.serve().await
}
