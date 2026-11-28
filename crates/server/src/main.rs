use losig_core::leaderboard::Leaderboard;

use crate::{dispatch::Dispatch, services::Services, ws_server::WsServer};

#[cfg(feature = "tui")]
use crate::tui::GameTui;

// env_logger is only used by the headless build (`--no-default-features`). Cargo can't make a
// dependency conditional on a feature being *off*, so mark it used here to silence the
// unused-dependency lint in the TUI build.
#[cfg(feature = "tui")]
use env_logger as _;

mod action;
mod command;
mod dispatch;
mod events;
mod foes;
mod game;
mod sense;
mod sense_bounds;
mod services;
mod stage;
mod tiled;
mod world;
mod ws_server;

#[cfg(feature = "tui")]
mod tui;

fn main() {
    // Set up logging first: the network and game threads log as soon as they start
    #[cfg(feature = "tui")]
    {
        tui_logger::init_logger(log::LevelFilter::Debug).unwrap();
        tui_logger::set_default_level(log::LevelFilter::Debug);
    }

    #[cfg(not(feature = "tui"))]
    env_logger::Builder::from_default_env()
        .target(env_logger::Target::Stdout)
        .filter_level(log::LevelFilter::Debug)
        .init();

    let (server, sm_tx, cm_rx) = WsServer::new();
    server.run();

    let world = tiled::load_default().unwrap();
    let leaderboard = Leaderboard::default();
    let services = Services::new(world, leaderboard, sm_tx);

    let dispatch = Dispatch::new(services.clone(), cm_rx);
    dispatch.run();

    #[cfg(feature = "tui")]
    {
        let mut tui = GameTui::new(services);
        tui.run().expect("Could not start TUI");
    }

    #[cfg(not(feature = "tui"))]
    {
        log::info!("Server running in headless mode. Press Ctrl+C to stop.");
        // Wait for Ctrl+C signal
        let _ = std::sync::mpsc::channel::<()>().1.recv();
    }
}
