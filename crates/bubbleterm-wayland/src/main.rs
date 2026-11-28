use std::{collections::BTreeMap, env, path::PathBuf};

use anyhow::{Context, Result, bail};
use bubbleterm_pty::{LaunchSpec, PtySession, ShellKind};
use bubbleterm_wayland::{
    CellMetrics, INITIAL_SURFACE_SIZE, pty_size_for_surface, run_wayland_window,
};

const CELL_METRICS: CellMetrics = CellMetrics {
    width: 9,
    height: 18,
};

fn main() -> Result<()> {
    let mut args = env::args_os().skip(1);
    match args.next() {
        None => {}
        Some(arg) if (arg == "--help" || arg == "-h") && args.next().is_none() => {
            println!("Usage: bubbleterm\n\nOpen a Wayland terminal with the current user's shell.");
            return Ok(());
        }
        Some(arg) => bail!("unexpected argument {arg:?}; see bubbleterm --help"),
    }

    let shell = env::var_os("SHELL")
        .filter(|shell| !shell.is_empty())
        .map_or_else(|| PathBuf::from("/bin/sh"), PathBuf::from);
    let spec = LaunchSpec {
        shell,
        args: Vec::new(),
        working_directory: None,
        environment: BTreeMap::from([("TERM".into(), "xterm-256color".into())]),
        kind: ShellKind::Host,
    };
    let size = pty_size_for_surface(INITIAL_SURFACE_SIZE, CELL_METRICS)?
        .context("initial window size must be non-zero")?;
    let session = PtySession::spawn(&spec, size)
        .with_context(|| format!("could not start shell {}", spec.shell.display()))?;
    run_wayland_window(session, CELL_METRICS)
}
