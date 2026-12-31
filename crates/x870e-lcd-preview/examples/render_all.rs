//! Writes a PNG of every screen: `cargo run --example render_all -- OUT_DIR [PACK_DIR]`.
//! Uses made-up sensor values and never touches the device.

use std::path::PathBuf;
use std::time::Duration;

use x870e_lcd_assets::{AssetPack, Skin};
use x870e_lcd_core::{HwLayout, SensorMetric, TelemetrySnapshot};
use x870e_lcd_preview::{render, Screen};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1).map(PathBuf::from);
    let out = args.next().ok_or("usage: render_all OUT_DIR [PACK_DIR]")?;
    std::fs::create_dir_all(&out)?;
    let skin = match args.next() {
        Some(dir) => Skin::from_pack(&AssetPack::open(&dir)?),
        None => Skin::built_in(),
    };
    skin.problems.iter().for_each(|p| eprintln!("{p}"));

    let snapshot = TelemetrySnapshot::sample();
    use SensorMetric::*;
    let slots = |first: SensorMetric| {
        let metrics = [first, GpuTemp, RamUsage, CpuFreq, RamUsed];
        metrics.map(|m| m.format(&snapshot)).map(|(l, v)| (l.to_string(), v)).to_vec()
    };
    let mut screens = Vec::new();
    for layout in [HwLayout::Single, HwLayout::Dual, HwLayout::Triple, HwLayout::Multi] {
        for theme in 0..=4 {
            let first = if layout == HwLayout::Multi { CpuModel } else { CpuTemp };
            let name = format!("{layout:?}-theme{theme}").to_lowercase();
            screens.push((name, Screen::Monitor { layout, theme, slots: slots(first), background: None }));
        }
    }
    let (title, value) = ("CPU TEMPERATURE".into(), "95.5\u{2103}".into());
    screens.push(("warning".into(), Screen::Warning { title, value }));
    screens.push(("wallpaper".into(), Screen::Wallpaper(0)));
    screens.push(("animation".into(), Screen::Animation(1)));
    screens.push(("off".into(), Screen::Off));
    for (name, screen) in screens {
        let preview = render(&screen, &skin, Duration::ZERO);
        preview.image.save(out.join(format!("{name}.png")))?;
        println!("{name}: {}", preview.notes.join(" "));
    }
    Ok(())
}
