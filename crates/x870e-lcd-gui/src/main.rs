mod animations;
mod app;
mod crop;
mod style;
mod tabs;
mod worker;

use anyhow::{bail, Result};
use app::App;
use eframe::egui::Vec2;
use x870e_lcd_core::LcdModel;

const HELP: &str = "\
Desktop GUI for the LCD panels of the ASUS ROG Crosshair X870E motherboards (Extreme, Glacial)

Usage: x870e-lcd-gui [OPTIONS]

Options:
      --demo               Run without the panel, with made-up sensor values
      --glacial            With --demo: as if the panel were that of a Glacial
      --screenshots <DIR>  With --demo: save a picture of each tab to DIR and quit
  -h, --help               Print help
  -V, --version            Print version";

/// Entry point for the ROG X870E LCD graphical management application.
fn main() -> Result<()> {
    tracing_subscriber::fmt::init();

    let mut demo = false;
    let mut glacial = false;
    let mut screenshots = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--demo" => demo = true,
            "--glacial" => glacial = true,
            "--screenshots" => match args.next() {
                Some(dir) => screenshots = Some(dir.into()),
                None => bail!("--screenshots needs a directory"),
            },
            "-h" | "--help" => {
                println!("{HELP}");
                return Ok(());
            }
            "-V" | "--version" => {
                println!("x870e-lcd-gui {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            other => bail!("unknown option {other} (see --help)"),
        }
    }
    if (screenshots.is_some() || glacial) && !demo {
        bail!("--screenshots and --glacial work with --demo only");
    }
    if let Some(dir) = &screenshots {
        std::fs::create_dir_all::<&std::path::PathBuf>(dir)
            .map_err(|e| anyhow::anyhow!("cannot create {}: {e}", dir.display()))?;
    }
    let demo = demo.then_some(if glacial { LcdModel::Glacial } else { LcdModel::Extreme });

    let session_type = std::env::var("XDG_SESSION_TYPE").unwrap_or_else(|_| "desktop".to_string());
    tracing::info!("Starting ROG X870E LCD Tool (session: {session_type})");

    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title("ROG X870E LCD Tool")
            .with_inner_size(Vec2::new(1080.0, 760.0))
            .with_min_inner_size(Vec2::new(740.0, 520.0))
            .with_drag_and_drop(true),
        ..Default::default()
    };

    eframe::run_native(
        "ROG X870E LCD Tool",
        options,
        Box::new(move |cc| Ok(Box::new(App::new(cc, demo, screenshots)))),
    )
    .map_err(|e| anyhow::anyhow!("GUI runtime error: {}", e))
}
