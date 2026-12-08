//! Startup: the daemon subscription, and watches on the config and the
//! stylesheets.

use crate::drawer::{Board, Msg};
use bar_anchor::{boot, link};
use gtk::glib;
use gtk::prelude::*;
use rh_core::protocol::{Event, SubKind};
use std::io::{BufRead, BufReader};

/// Subscribes to the daemon. Through rh-core rather than
/// `link::connect_unix`, which would skip its check that the runtime
/// directory is the user's own (mode 0700).
fn subscribe() -> std::io::Result<Box<dyn BufRead + Send>> {
    let s =
        rh_core::protocol::subscribe_raw_stream(SubKind::Board).map_err(std::io::Error::other)?;
    Ok(Box::new(BufReader::new(s)))
}

pub fn main() -> glib::ExitCode {
    if boot::version_flag("rh-board", env!("CARGO_PKG_VERSION")) {
        return glib::ExitCode::SUCCESS;
    }
    let app = boot::application("io.github.nathanielinman.Roundhouse");
    boot::on_activate_once(&app, |app| {
        if !bar_anchor::drawer::layer_shell_available() {
            eprintln!("rh-board: no wlr-layer-shell here; the drawer is a plain window");
        }
        let (tx, rx) = async_channel::unbounded::<Msg>();
        // One drawer open at a time across the apps: another app's drawer
        // opening closes this one.
        let drawers = boot::join_drawers("roundhouse", &tx, || Msg::OtherDrawerOpened);
        let board = Board::new(app);
        {
            let (board, app) = (board.clone(), app.clone());
            boot::on_terminate(move || board.quit(&app));
        }
        let config = {
            let tx = tx.clone();
            boot::watch_files([rh_core::paths::config_file()], move || {
                let _ = tx.send_blocking(Msg::Config);
            })
        };
        let styles = {
            let tx = tx.clone();
            let files = [
                Some(rh_core::paths::style_file()),
                bar_anchor::look::shared_style_file(),
            ];
            boot::watch_files(files.into_iter().flatten(), move || {
                let _ = tx.send_blocking(Msg::Style);
            })
        };
        link::follow(
            "rh-board",
            subscribe,
            |line| serde_json::from_str::<Event>(line).ok(),
            move |l| tx.send_blocking(Msg::Link(l)).is_ok(),
        );
        boot::run_loop(rx, (drawers, config, styles), move |msg| board.handle(msg));
    });
    app.run_with_args::<&str>(&[])
}
