//! Notes and reminders without a window, for bread-shell and other panels. It
//! answers on `$XDG_RUNTIME_DIR/breadpad.sock` (see PROTOCOL.md), and sets the
//! reminders again after a restart, which systemd forgets.

mod reminders;
mod serve;

use std::path::PathBuf;

use anyhow::{Context, Result};
use breadpad_shared::{config::Config, store::Store};

fn main() -> Result<()> {
    match std::env::args().nth(1).as_deref() {
        None => {}
        Some("--version") => {
            println!("breadpadd {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Some(_) => {
            println!("Usage: breadpadd\n\nKeeps notes and reminders for the panels of Bread OS.");
            return Ok(());
        }
    }
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::from_default_env()
                .add_directive("breadpadd=info".parse()?),
        )
        .init();

    let runtime = std::env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is not set")?;
    let runtime = PathBuf::from(runtime);
    let lock = std::fs::File::create(runtime.join("breadpadd.lock"))?;
    lock.try_lock().context("breadpadd is already running")?;

    let store = Store::new()?;
    // First, since reminders that were missed are shown through it.
    let listener = serve::bind(&runtime.join("breadpad.sock"))?;
    if let Err(e) = reminders::set_again(&store, &Config::load()?, &runtime) {
        tracing::error!("reminders could not be set again: {e:#}");
    }
    serve::run(&listener, &store, &reminders::Systemd);
    Ok(())
}
