# ROG X870E Motherboard LCD Tool

A native, high-performance Linux driver, CLI daemon, and desktop GUI written in **Rust** to control, customize, flash images, and stream real-time hardware telemetry to the 5-inch onboard color LCD panels on ASUS ROG Crosshair X870E motherboards (supporting both the ROG Crosshair X870E Extreme `0b05:1c83` and ROG Crosshair X870E Glacial `0b05:1d93`).

> [!WARNING]
> **Experimental Software & Disclaimer**: This tool is an independently developed project and is not affiliated with or endorsed by ASUSTeK Computer Inc. Interacting directly with the onboard display microcontroller and flashing data to its SPI memory carries inherent risk. **You use this software entirely at your own risk.** If your panel stops responding, see [Emergency Recovery (Restoring the LCD)](#emergency-recovery-restoring-the-lcd) below.

---

## Features

- **Rootless Access**: Seamlessly control the panel without `sudo` via clean udev rules.
- **Hardware Monitor Modes & Layouts**:
  - `Single`: 1 large sensor dial.
  - `Dual`: 2 sensor gauges.
  - `Triple`: 3 sensor gauges.
  - `Multi`: 5 sensor gauges (uses theme 3).
  - **Themes**: The background videos of the panel (**themes 0 to 3**; theme 4 shows the BIOS Flashback video).
  - **Custom Sensor Assignments**: Choose what appears in each slot (CPU Package Temp, CPU Core Frequency, CPU Utilization %, GPU Temp, GPU Utilization %, RAM Usage, RAM Usage %, CPU Model Name).
- **Power & Safety Controls**:
  - **Standby Wallpaper ("When system is in sleep, hibernate or soft off states")**: Hardware-level setting (`0x5c` byte 16) that plays built-in animation 0 on 5V standby power when the PC enters sleep, hibernate, or soft-off.
  - **Temperature Warning Alerts**: Configurable temperature warning thresholds (75°C, 80°C, 85°C, 90°C, 95°C, 100°C) triggering visual alerts when components overheat.
- **Multi-Slot Image Storage & Display**:
  - **Built-in Default Wallpapers (ROM Presets 0..=5)**: Instantly switch between all 6 factory built-in wallpapers (Presets 0, 1, 2, 3, 4, and 5).
  - **Custom Flash Storage Slots (Slots 0..=31)**: Upload and store multiple custom images into the motherboard's 64MB SPI flash.
  - **Rock-Solid Hardware Safety**: Automatically scales, crops, and encodes to the panel's native **720 × 1280** resolution using standard JFIF YUV 4:2:0 JPEG with component IDs (1, 2, 3), preventing STM32H7 hardware decoder faults and black screens.
  - **Lockstep Hardware ACKs**: Every 4096-byte chunk waits for controller SPI flash write acknowledgment (`ee 14`) and finalize confirmation (`ee 13 00 ff`).
  - **Erase Slot**: Clear custom images from specific flash slots and restore factory defaults.
- **Built-in ROG Animations**: Switch between built-in ROG animation presets (`Preset 0` and `Preset 1`).
- **Backlight Brightness**: Smooth brightness adjustment from 0% to 100% with quick preset buttons.
- **Desktop GUI (`x870e-lcd-gui`)**: Sleek ROG-themed desktop interface built with `egui` with a preview drawn by the rules of the panel's own firmware, live sensor slot mapping, asynchronous non-blocking image flashing worker, and dedicated power/safety controls.
- **Asset Packs**: Extract the fonts and icons from your own firmware file for an exact preview, or make a pack with your own fonts, images and animations. See [docs/asset-packs.md](docs/asset-packs.md).
- **Headless CLI (`x870e-lcd`)**: Lightweight binary for scripting, keybinds, and running background systemd telemetry services.
- **Live Screen Streamer (`x870e-lcd-stream`)**: Stream live 720×1280 video, real-time custom telemetry dashboards, test patterns, or raw video piped from `ffmpeg` directly to the panel with both CLI and GUI interfaces.
- **Firmware Patcher (`x870e-lcd-patcher`)**: Applies the verified tear-free live video streaming patch to stock ASUS FW 0109 with automatic Sum32 checksum calculation.
- **Native USB Firmware Flasher (`x870e-lcd-flash`)**: Experimental Linux tool to flash firmware directly to the panel over USB without Windows.

---

## Installation

### Option A: Precompiled Release Binaries

Prebuilt standalone Linux binaries are available in the [GitHub Releases](../../releases) section:
1. Download the release binaries: `x870e-lcd-stream`, `x870e-lcd-patcher`, `x870e-lcd-flash`, `x870e-lcd-gui`, and `x870e-lcd` (or the archive `x870e-lcd-tools-linux-x86_64-*.tar.gz`).
2. Make them executable:
   ```bash
   chmod +x x870e-lcd-stream x870e-lcd-patcher x870e-lcd-flash x870e-lcd-gui x870e-lcd
   ```
3. (Optional) Copy them to your user bin directory:
   ```bash
   mkdir -p ~/.local/bin
   cp x870e-lcd-stream x870e-lcd-patcher x870e-lcd-flash x870e-lcd-gui x870e-lcd ~/.local/bin/
   ```

---

### Option B: Building from Source

#### 1. Install Build Dependencies

##### Arch Linux / CachyOS / Manjaro:
```bash
sudo pacman -S --needed base-devel rust cargo libusb pkgconf
```

##### Ubuntu / Debian / Pop!_OS:
```bash
sudo apt update
sudo apt install -y build-essential cargo rustc libusb-1.0-0-dev libudev-dev pkg-config libxkbcommon-dev
```

##### Fedora / RHEL:
```bash
sudo dnf install -y gcc gcc-c++ cargo rust libusb1-devel systemd-devel pkgconf-pkg-config libxkbcommon-devel
```

#### 2. Compile

Clone this repository and compile with Cargo in release mode:

```bash
git clone https://github.com/<your-username>/x870e-lcd-tool.git
cd x870e-lcd-tool

cargo build --release
```

The compiled binaries will be generated at:
- **GUI Application**: `target/release/x870e-lcd-gui`
- **CLI Tool**: `target/release/x870e-lcd`
- **Live Screen Streamer**: `target/release/x870e-lcd-stream`
- **Firmware Patcher**: `target/release/x870e-lcd-patcher`
- **USB Firmware Flasher**: `target/release/x870e-lcd-flash`

#### 3. (Optional) Install System-Wide
```bash
sudo install -Dm755 target/release/x870e-lcd-gui /usr/local/bin/
sudo install -Dm755 target/release/x870e-lcd /usr/local/bin/
sudo install -Dm755 target/release/x870e-lcd-stream /usr/local/bin/
sudo install -Dm755 target/release/x870e-lcd-patcher /usr/local/bin/
sudo install -Dm755 target/release/x870e-lcd-flash /usr/local/bin/
```

---

## Device Permissions (Udev Rules)

To control the LCD panel, upload images and animations, and stream without needing `sudo`, install the included udev rule. Only flashing firmware still needs `sudo`:

```bash
sudo rm -f /etc/udev/rules.d/99-x870e-lcd.rules   # from older versions
sudo cp udev/70-x870e-lcd.rules /etc/udev/rules.d/
sudo udevadm control --reload-rules && sudo udevadm trigger
```

The rule gives access to the user who is logged in at the computer itself (`uaccess` of systemd-logind).
Older versions gave it to every account, which would also have let any program replace the panel's firmware.
Over SSH, or in a service that runs while nobody is logged in, use `sudo` or a rule of your own for a group.

---

## Using the Desktop GUI

Launch the graphical interface:

```bash
./target/release/x870e-lcd-gui
```

The left side shows what the panel shows, or would show, with the current sensor values and
brightness. The line below it says whether it is on the panel or only a preview, and what
differs from the real screen. The panel stores its background videos, animations and
wallpapers itself, so the preview can only show them if you have them in an asset pack.

- **Display**: turn the screen on or off, set the brightness, choose what the panel shows,
  keep it on while the PC sleeps, and set the temperature warning.
- **Hardware Monitor**: number of sensors (1, 2, 3 or 5), theme, the sensor in each place, and
  the live updates.
- **Images**: factory wallpapers and your own images. Add an image with **+ Add image** or by
  dropping a file on the window, choose the part to show, and upload it. The panel has 32
  slots (0 to 31). **Slot tools** upload to or erase a given slot.
- **Your Animations**: with the custom firmware, your own animation or picture full screen or behind the
  hardware monitor, at the start and on standby. The tab converts a video, plays it in the preview at its
  real speed, uploads it and says what the panel makes of it.
- **Assets**: extract an asset pack from your firmware file, select a pack, see all its images and what
  the preview uses, and preview the panel's warning screen.

The preview is made after the panel of the X870E Extreme. With a Glacial it is only a rough guide, and
the window says so.

`x870e-lcd-gui --demo` runs without the panel, with made-up sensor values. `--glacial` makes it act like
a Glacial.

---

## Using the Command-Line Interface (CLI)

The CLI binary is located at `target/release/x870e-lcd`.

### 1. Check Connection
```bash
./target/release/x870e-lcd info
```

### 2. Multi-Slot Custom Image Flashing & Switching
```bash
# Upload an image to Custom Flash Slot 0
./target/release/x870e-lcd set-image /path/to/picture.png --slot 0 --fit cover --quality 90

# Upload a second image to Custom Flash Slot 1
./target/release/x870e-lcd set-image /path/to/second.png --slot 1 --fit cover --quality 90

# Switch active screen to Custom Slot 0 or Slot 1
./target/release/x870e-lcd mode custom-slot --index 0
./target/release/x870e-lcd mode custom-slot --index 1
```

### 3. Factory Default Wallpapers (ROM Presets 0..=5)
```bash
# Switch between the 6 built-in ASUS ROG wallpapers
./target/release/x870e-lcd mode default-wallpaper --index 0   # Default Wallpaper Preset 0
./target/release/x870e-lcd mode default-wallpaper --index 1   # Default Wallpaper Preset 1
./target/release/x870e-lcd mode default-wallpaper --index 2   # Default Wallpaper Preset 2
./target/release/x870e-lcd mode default-wallpaper --index 3   # Default Wallpaper Preset 3
./target/release/x870e-lcd mode default-wallpaper --index 4   # Default Wallpaper Preset 4
./target/release/x870e-lcd mode default-wallpaper --index 5   # Default Wallpaper Preset 5
```

### 4. Sleep & Standby Wallpaper Configuration
```bash
# Enable: Keep default wallpaper lit on 5V standby power during PC sleep/hibernate/soft-off
./target/release/x870e-lcd standby-wallpaper true

# Disable: Turn off LCD completely when PC sleeps
./target/release/x870e-lcd standby-wallpaper false
```
This and `brightness` change only what you give; the panel keeps its other settings.

The mainboard tells the panel when the PC starts or goes off. A panel that restarted by itself since then, for
example after a flash, takes the PC for off. If nothing is set for standby its screen then stays dark until a
program shows something, or until the PC is restarted.

### 5. Erase Custom Flash Memory
```bash
# Wipes custom image from a specific SPI flash slot (e.g. slot 0) and restores factory wallpaper
./target/release/x870e-lcd erase --slot 0
```

### 6. Switch Operating Modes
```bash
# Built-in Animations (0 or 1)
./target/release/x870e-lcd mode animation --index 0
./target/release/x870e-lcd mode animation --index 1

# Hardware monitor layouts and themes (0 to 3; 4 shows the BIOS Flashback video)
./target/release/x870e-lcd mode monitor --layout single --theme 1
./target/release/x870e-lcd mode monitor --layout dual --theme 2
./target/release/x870e-lcd mode monitor --layout triple --theme 4
./target/release/x870e-lcd mode monitor --layout multi --theme 3

# Turn Screen Off
./target/release/x870e-lcd mode off
```

### 7. Asset Packs
```bash
# Extract the fonts and icons from your own firmware file
./target/release/x870e-lcd assets extract ALDR4-S7R7-0109.bin
./target/release/x870e-lcd assets list
```
These commands do not use the panel. See [docs/asset-packs.md](docs/asset-packs.md).

The animations, wallpapers and theme backgrounds are in a second image that is not part of ASUS's
download. The custom firmware (built with `FLASH_READ=1`) can copy it from the panel. This only reads,
continues after an error and checks the checksum:
```bash
./target/release/x870e-lcd backup-flash --output ~/lcd-backup/preload.bin
./target/release/x870e-lcd assets extract ALDR4-S7R7-0109.bin --preload ~/lcd-backup/preload.bin
```
In the GUI, the **Assets** tab has the same: **Copy from the panel...**, then choose your firmware file and
press **Extract**. The copy belongs to ASUS: keep it to yourself. The command refuses to write into a git repository.

### 8. Your Own Animations
Needs the custom firmware built with `ANIM=1`, which only exists for the X870E Extreme. ASUS's firmware
stores such files but never shows them, so the commands stop with a message there, and also on a Glacial.
```bash
# Convert a video with ffmpeg; frame rate and quality are chosen so that the file fits. No panel needed
./target/release/x870e-lcd animation prepare video.mp4 waves.avi --length 10
# A picture for the background of the hardware monitor
./target/release/x870e-lcd animation prepare photo.png photo.jpg
# Would the panel take this file?
./target/release/x870e-lcd animation check waves.avi

# Store it (about 20 to 30 s per MB) and show it
./target/release/x870e-lcd animation upload waves.avi --slot 0
./target/release/x870e-lcd animation show --slot 0
# Behind the hardware monitor, and back to the built-in video
./target/release/x870e-lcd animation background --slot 0 --layout triple --theme 2
# A custom image, also one stored with set-image (the first builds of the custom firmware refuse those)
./target/release/x870e-lcd animation background --image --slot 1
./target/release/x870e-lcd animation background --off
# At the start and on standby
./target/release/x870e-lcd animation startup --running 0 --standby off
./target/release/x870e-lcd animation state
```
A choice lasts until the panel's next start. `--save` also writes it to the panel's flash, but only after the
panel has loaded and accepted the files. The panel keeps all choices in one record, so saving one saves the
others too, and so does `brightness`. Copies of uploaded animations are kept in `~/.config/x870e-lcd/animations`
for the preview. All of this has been tested with a model of the firmware, not yet on a panel.

### 9. Adjust Backlight Brightness
```bash
./target/release/x870e-lcd brightness 100
./target/release/x870e-lcd brightness 50 --standby-wallpaper true
```

### 10. Run Telemetry Daemon with Temperature Warning Alerts
```bash
# Stream Triple Info with visual alert if CPU/GPU reaches or exceeds 80°C
./target/release/x870e-lcd monitor --layout triple --theme 2 --temp-warning 80 --interval 0.8

# Stream Multi Info (5 gauges) every 1.0 second
./target/release/x870e-lcd monitor --layout multi --theme 3 --interval 1.0
```

---

## Automatic Background Service (systemd)

To keep the screen continuously updated with live telemetry in the background:

1. Create a user service file at `~/.config/systemd/user/x870e-lcd.service`:

```ini
[Unit]
Description=ASUS ROG Crosshair X870E LCD Telemetry Service
After=default.target

[Service]
ExecStart=%h/.local/bin/x870e-lcd monitor --layout multi --theme 3 --interval 1.0
Restart=always
RestartSec=3

[Install]
WantedBy=default.target
```

2. Enable and start the service:
```bash
systemctl --user daemon-reload
systemctl --user enable --now x870e-lcd.service
```

3. Check service status or logs:
```bash
systemctl --user status x870e-lcd.service
journalctl --user -u x870e-lcd.service -f
```

---

## Live Screen Streaming (`x870e-lcd-stream`)

> [!NOTE]
> Streaming works with the X870E Extreme only. On a Glacial, `x870e-lcd-stream` and `x870e-lcd backup-flash` stop with a message before they send anything.

Stream custom 720×1280 content directly to the onboard LCD panel, without tearing at about 2 to 2.5 frames per second (requires the patched firmware).

- **Videos play at their real speed.** Whenever the panel is ready it gets the newest frame, and the frames in between are left out. The tool measures how long a frame takes to send, so the rate follows from what the connection can take.
- **Wait after each frame** (`--pacing-ms`, 200 or 250 ms by default). The firmware does not say when it has drawn a frame, and a frame that arrives too early overwrites the picture being drawn. Shorter waits give more frames per second but can tear; the tool then shows a warning.
- **Unchanged pictures are not sent again**, except once every 30 seconds.
- The CLI and the GUI show the real frame rate, the highest rate possible with the measured transfer time, the frames of the video that were skipped before sending (more than the panel can show, or than the limit allows), and the unchanged ones.

**With the custom firmware** (built with `STREAM=1`) the tool sends JPEG frames instead, at up to the
panel's refresh rate of about 30 per second. It finds this out by itself; other firmware gets raw frames
as described above. The panel reports each frame it shows, so there is no fixed wait and `--pacing-ms`
has no effect. `--max-fps 10` sends fewer frames, and `--method raw` uses raw frames with
`--pacing-ms` here too. Both are also in the window, under "Sending". If the connection is too slow, the quality goes down first and then the
frame rate; if the panel is, only the frame rate. The video stays in real time. `x870e-lcd-stream diag` shows the firmware's own counters,
timings and clocks, also while another program streams. The tool knows version 2 of the stream's
protocol; with another version it sends raw frames and says so. The first version
of the custom firmware disturbed the picture with each frame on a real panel. Newer builds give the display
priority, which cured it there; `diag` counts what is left as "display underruns", and
`x870e-lcd-stream display --slow-clock on` tries a slower display clock until the panel restarts.

### 1. Interactive Desktop GUI
Launch the graphical streaming console:
```bash
./target/release/x870e-lcd-stream
# or explicitly:
./target/release/x870e-lcd-stream gui
# Without the panel, to look around:
./target/release/x870e-lcd-stream gui --demo
```
- **Live 720×1280 Preview**: Renders real-time WYSIWYG display preview.
- **Source Selection**: Switch between Live System Dashboard, Test Patterns, and Custom Images.
- **Visual Customization**: Choose between themes (ROG Red, Cyber Cyan, Matrix Green, Amber Gold, Neon Purple) and customize dashboard titles.
- **Video Playback**: Pause, restart and change the position; the video goes on where it was when you change scaling or rotation.
- **Hardware Pacing Slider**: The wait after each frame (250 ms by default). Less than 200 ms has to be allowed first, because it may tear.

### 2. Headless Telemetry Dashboard (CLI)
Run a live system dashboard headlessly with real-time CPU, GPU, RAM, clock, and load metrics:
```bash
# Default ROG Red theme
./target/release/x870e-lcd-stream dashboard

# Custom Cyber Cyan theme and title
./target/release/x870e-lcd-stream dashboard --title "EXTREME RIG" --theme cyber --pacing-ms 250
```

### 3. Display Test Patterns
```bash
./target/release/x870e-lcd-stream pattern vertical-split
./target/release/x870e-lcd-stream pattern colorbars
./target/release/x870e-lcd-stream pattern gradient
```

### 4. Stream Video / Animations with FFmpeg
Video files play directly (needs `ffmpeg` and `ffprobe`):
```bash
./target/release/x870e-lcd-stream video my_video.mp4 --scale fill
```
Or pipe raw frames into `x870e-lcd-stream pipe`. Each frame counts as due when it arrives, so the
writing program has to keep the time (`-re`). If it writes as fast as it can, give the frame rate
with `--fps` instead:
```bash
ffmpeg -re -i my_video.mp4 -vf "scale=720:1280:force_original_aspect_ratio=increase,crop=720:1280" -f rawvideo -pix_fmt bgra - | ./target/release/x870e-lcd-stream pipe
ffmpeg -i my_video.mp4 -vf "fps=30,scale=720:1280" -f rawvideo -pix_fmt bgra - | ./target/release/x870e-lcd-stream pipe --fps 30
```

---

### 5. Own Font and Background
The dashboard uses the asset pack selected in the GUI, or the one given with `--pack`
(`--pack none` for the built-in look). See [docs/asset-packs.md](docs/asset-packs.md).

---

## Firmware Patcher (`x870e-lcd-patcher`)

Official ASUS stock firmware `0109` contains several firmware bugs that prevent live video streaming: an immediate shadow reload mid-frame that tears scanlines, a 3.68 MB synchronous CPU `memcpy` that saturates the external PSRAM bus, and dynamic bitmap heap exhaustion that crashes stock wallpapers.

`x870e-lcd-patcher` applies the unified 3-part patch suite to official stock firmware `0109` to enable 100% clean, tear-free live video streaming while preserving all factory wallpapers and animations.

> [!NOTE]
> Firmware patching and USB firmware flashing are currently designed and verified specifically for the ROG Crosshair X870E Extreme (`0b05:1c83`, FW 0109). Custom streaming patches should not be flashed onto a Glacial panel. `x870e-lcd-flash` only looks for the Extreme's panel and for the update mode `0b05:1c82`. It is not known whether a Glacial uses the same id in update mode, so do not run it there. The patcher accepts only the exact official file, or one it has patched before; it does not repair damaged files.

```bash
# 1. Inspect firmware (validates Sum32 checksum and patch status):
./target/release/x870e-lcd-patcher info ALDR4-S7R7-0109.bin

# 2. Apply the video streaming patch:
./target/release/x870e-lcd-patcher patch ALDR4-S7R7-0109.bin -o ALDR4-S7R7-patched-0109.bin

# 3. Compare original and patched binaries:
./target/release/x870e-lcd-patcher diff ALDR4-S7R7-0109.bin ALDR4-S7R7-patched-0109.bin
```

---

## Firmware Flasher (`x870e-lcd-flash`) & Safety Guidelines

> [!CAUTION]
> ### ⛔ DO NOT USE WINE OR PROTON TO FLASH FIRMWARE!
> **NEVER attempt to run ASUS's Windows `AIOFanFWUpdate.exe` tool under Wine or Proton on Linux.**
> During firmware flashing, the panel restarts and switches from normal application mode (`0b05:1c83`) to USB bootloader mode (`0b05:1c82`). Wine does not handle dynamic USB device disconnect/re-enumeration handshakes properly. Flashing under Wine will abort mid-transfer, risking leaving your panel in an unresponsive or bricked bootloader state.
> 
> If you wish to use the official ASUS updater, **boot natively into Windows or Windows PE**.

> [!WARNING]
> ### ⚠️ EXPERIMENTAL SOFTWARE — USE AT YOUR OWN RISK
> `x870e-lcd-flash` is an independent, reverse-engineered Linux utility that communicates directly with the STM32H7 bootloader over USB.
> **This tool is experimental. Flashing firmware always carries inherent risk. You use this software entirely at your own risk.**
> The author and contributors accept **NO LIABILITY** whatsoever for bricked devices, lost data, damaged hardware, or hardware repair costs. If you do not accept this risk, do not flash your device.

### Using `x870e-lcd-flash` on Linux

The tool is only for the **ROG Crosshair X870E Extreme**. It asks which motherboard you have and continues only when you type `EXTREME`. A panel in Update Mode does not show which board it belongs to, so the tool cannot check this for you. If the panel of a Glacial (`0b05:1d93`) is connected, it refuses. In a script, use `--board x870e-extreme`.

1. **Check the image (Dry Run)**, without touching the hardware:
   ```bash
   ./target/release/x870e-lcd-flash ALDR4-S7R7-patched-0109.bin --dry-run
   ```
   Accepted are the official firmware 0109 and that firmware with the streaming patch, both compared byte for byte. A damaged file is refused and never repaired.

2. **Flash Firmware over USB**:
   The tool puts the panel into Update Mode (`0b05:1c82`), erases the image partition, sends 2047 blocks and waits for the ACK of each one. Only when every block was acknowledged does it send `DevRst`, which verifies the Sum32 and restarts the panel:
   ```bash
   sudo ./target/release/x870e-lcd-flash ALDR4-S7R7-patched-0109.bin
   ```
   Replacing the firmware always needs `sudo`; the tool stops before it sends anything without it. The udev rule leaves out the Update Mode on purpose.

3. **If flashing fails in the middle**: **leave the power on**, do not shut down, restart or suspend. The panel is not restarted and should still be in Update Mode. Run the tool again:
   ```bash
   sudo ./target/release/x870e-lcd-flash ALDR4-S7R7-0109.bin --no-reboot
   ```

#### Custom firmware

`--allow-custom` allows other images. They must have the right size and Sum32, a plausible vector table, a version string and the recovery marker `X870E-LCD-RESCUE-2` of firmware that goes to Update Mode by itself after failed starts. You have to type a longer confirmation in a terminal.

**These checks cannot prove that an image starts.** They only find some images that surely do not. `--no-recovery-i-accept-the-risk` also allows an image without the marker. If such an image does not start, the panel may be lost until ASUS repairs the board.

Every custom image needs `--stock FILE` with the official firmware 0109. The file is checked before anything is sent, so that the way back is at hand.

```bash
# Look at the plan first, nothing is sent
./target/release/x870e-lcd-flash custom.bin --allow-custom --stock ALDR4-S7R7-0109.bin --dry-run
sudo ./target/release/x870e-lcd-flash custom.bin --allow-custom --stock ALDR4-S7R7-0109.bin
```

Before you start: stop all programs that use the panel (GUI, telemetry service, streaming), switch off automatic suspend, and leave the power on until the tool is done. The image is flashed once. If it has the recovery marker, the tool then waits until the panel starts it. Leave PC and panel on for two minutes after that.

For an image without the marker (`--no-recovery-i-accept-the-risk`) the tool does not wait: when it ends without an error, the flash is complete, but that does not show that the firmware starts. Look at the panel, or for `0b05:1c83` in `lsusb`.

Ctrl-C or a closed terminal does not stop a flash that is being written: the tool finishes it first.

#### Recovery test (optional)

After each flash, firmware with the recovery marker is **on trial**: its first instructions leave a request for Update Mode, and only after 60 seconds of working USB is it taken back. If the image crashes before that, the panel should come back in Update Mode, where it can be flashed again. Whether the bootloader of your panel does this can only be found out by trying, so `--recovery-test` tries it with an image that works. Once for each panel is enough, best with the first custom image:

```bash
sudo ./target/release/x870e-lcd-flash custom.bin --allow-custom --stock ALDR4-S7R7-0109.bin --recovery-test
```

1. The image is flashed and the panel starts it (up to 30 s after the flash).
2. The tool tells the firmware at once to crash on purpose. The panel goes dark and must appear as `0b05:1c82` (up to 40 s). Then the recovery is **proven on this panel**.
3. The same image is flashed again, without a new question.
4. The tool watches the panel for 75 s. Leave PC and panel alone for two minutes.

All of this is about the panel at the USB port where the tool found it. Another panel is never taken for it, even if that is the only one after a restart.

| The tool says | What it means |
|---|---|
| `RECOVERY PROVEN ON THIS PANEL` | An image that crashes during its trial can be repaired over USB. An image that the bootloader cannot even start is not covered |
| `THE IMAGE FAILED ITS TRIAL` | The image is bad, but the panel is in Update Mode. Flash stock with `--no-reboot` |
| `THE RECOVERY DOES NOT WORK ON THIS BOARD` | The panel works now, but a bad image could not be repaired. Type `FLASH STOCK` to go back at once, and do not try other custom images |
| `THE RECOVERY IS NOT PROVEN` | The panel did not restart after the request to crash. Treat it like the case above |
| The firmware refused the test | The image has already proven itself on this panel, or it is an older build without the test |
| The panel did not appear within 4 minutes | Leave the power on and run the tool with the stock file and `--catch` |

---

## ⚠️ Emergency Recovery (Restoring the LCD)

> [!CAUTION]
> **Not every state can be repaired over USB.** Flashing needs a panel that reaches Update Mode (`0b05:1c82`). If a bad firmware crashes before it can take the request for Update Mode, neither this tool nor the updater of ASUS can help. This has really happened: the whole motherboard had to go back to ASUS.

First look at how the panel shows up: `lsusb | grep 0b05`

| `lsusb` shows | What to do |
|---|---|
| `0b05:1c82` (Update Mode) | Leave the power on, flash the stock firmware with `--no-reboot` (Method A) |
| `0b05:1c83` all the time | Flash the stock firmware normally (Method A) |
| `0b05:1c83` for moments, again and again | Try `--catch` (Method A) |
| nothing at all | USB cannot help. Switch the power supply off for a minute and look again. If it stays away, contact ASUS |

### Method A: Using `x870e-lcd-flash` on Linux
Flash the official unpatched stock firmware `ALDR4-S7R7-0109.bin`:
```bash
sudo ./target/release/x870e-lcd-flash ALDR4-S7R7-0109.bin
```

For a panel that restarts again and again:
```bash
sudo ./target/release/x870e-lcd-flash ALDR4-S7R7-0109.bin --catch
```
The tool checks the image and asks its questions first. Then it waits up to 5 minutes for the panel, asks it for Update Mode as soon as it appears, and repeats this until the panel is there. This works only if the firmware lives long enough to take the request, so it can fail.

### Method B: Native Windows Recovery
1. **Download Official ASUS LCD Firmware**:
   * Visit the official ASUS ROG Crosshair X870E Extreme support portal:  
     [ASUS ROG Support - BIOS & Firmware](https://rog.asus.com/motherboards/rog-crosshair/rog-crosshair-x870e-extreme/helpdesk_bios/)
   * From the **BIOS & Firmware** tab, scroll to and expand the **Firmware** subsection.
   * Download: **ROG CROSSHAIR X870E EXTREME LCD Firmware v0109** (or latest release).
2. **Firmware Release Information**:
   * **Version**: `0109`
   * **Release Date**: `2025/09/03`
   * **File Size**: `1.06 MB`
   * **SHA-256 Checksum**:
     ```
     7D0F17FF087B1268EBD27A01E09D1C838FB6B2950AB6E86290079ED924A92C3A
     ```
3. **Flashing Procedure**:
   * Boot **natively** into Windows (or a Windows PE / Windows To-Go USB drive). **DO NOT use Wine.**
   * Extract and run the ASUS update tool executable (`ASUS_MB20245InchLCD_FW0109_UpdateTool`).
   * The tool needs a panel that it can reach over USB, like Method A. It then writes the factory firmware again.

---

## License

This project is licensed under the **GNU General Public License v3.0 (GPL-3.0-or-later)**. See [LICENSE](LICENSE) for details.
