#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use anyhow::Context;
use nomen::engine::Engine;
use nomen::preview::Previews;
use nomen::ui;

fn main() -> anyhow::Result<()> {
    let folder = std::env::args().nth(1);
    let runtime = tokio::runtime::Runtime::new().context("Cannot start the async runtime")?;
    // Lets UI callbacks, which run on this thread, spawn tasks.
    let _guard = runtime.enter();
    let data_dir = Engine::default_data_dir()?;
    let (engine, events) = runtime.block_on(Engine::open(&data_dir, Previews::detect()))?;
    ui::run(engine, events, folder)
}
