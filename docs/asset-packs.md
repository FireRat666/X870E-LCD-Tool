# Asset packs

An asset pack is a directory with the images, fonts, animations and colours that the
previews and the streamed dashboard draw with. You can extract one from your own firmware
file, or make one with your own files. Whatever a pack does not have is replaced by a free
built-in asset, and the programs say so.

Packs are in `$XDG_DATA_HOME/x870e-lcd/packs` (usually `~/.local/share/x870e-lcd/packs`),
one directory per pack. The directory name selects the pack: 1 to 64 letters, digits, `.`,
`_` and `-`, not starting with a dot.

A pack changes what this tool draws. It does not change the panel's own firmware.

## Extracting a pack

Only the files of the X870E Extreme are known. The assets of the X870E Glacial can be different,
and the GUI says so when a Glacial is connected.

```bash
x870e-lcd assets extract ALDR4-S7R7-0109.bin
x870e-lcd assets list
x870e-lcd assets check firmware
```

`--name` chooses the name (default `firmware`), `--force` replaces a pack of that name. The
GUI has the same under **Assets**.

| File | What it has |
|---|---|
| Firmware file (`ALDR4-S7R7-0109.bin`, 8 MB) | The 12 bitmap fonts, the 15 user interface images and the text colours |
| Preload image (56 MB, `--preload`) | The built-in animations, the wallpapers and the background videos of the themes |
| ASUS's MB Manager (`MB_ModelApp_*.zip` as downloaded, or `ASUS MB Manager.exe`; `--mb-manager`) | The six wallpapers, and previews of 174x300 pixels of both animations and three themes |

The preload image is flashed separately and is not part of the firmware file. Only the custom
firmware built with `FLASH_READ=1` can send it: `x870e-lcd backup-flash` copies it to a file.
If both are given, the preload image comes first and MB Manager fills the gaps. Tested with
version 1.01.10 of MB Manager; nothing of it is run. Extraction from the preload image
follows its documented header, but has only been tested with made-up data.

A firmware file is only read if its version is known: its version string, its size and the
SHA-256 of its asset area have to match. Files made by `x870e-lcd-patcher` are recognised,
because the patches do not touch the assets. To support another version, add an entry with
its addresses to `VERSIONS` in `crates/x870e-lcd-assets/src/firmware.rs`.

The extracted assets belong to ASUS. Keep them on your computer and do not share them.

## `pack.json`

```json
{
  "format": "x870e-lcd-assets",
  "version": 1,
  "name": "My pack",
  "author": "Me",
  "source": "drawn by me",
  "images": {
    "warning-icon": "images/warning.png",
    "wallpaper-0": "images/forest.jpg"
  },
  "fonts": {
    "value-large": { "type": "outline", "file": "fonts/MyFont.ttf" },
    "label-large": { "type": "bitmap", "file": "fonts/label.json" }
  },
  "animations": {
    "theme-1": { "type": "avi", "file": "animations/rain.avi" },
    "theme-2": { "type": "gif", "file": "animations/stars.gif" },
    "dashboard": { "type": "frames", "dir": "animations/loop", "fps": 25 }
  },
  "colors": { "label": "#E52553", "value": "#FFFFFF", "title": "#D9D9D9" }
}
```

`format`, `version` and `name` are required, everything else is optional. Unknown fields are
errors, so that a typing mistake does not go unnoticed. A program refuses a `version` it does
not know.

Paths are relative to the pack, with `/` between the parts. A path that leaves the pack, also
through a symbolic link, is refused.

### Names

Other names are allowed and ignored.

| Name | Kind | Use |
|---|---|---|
| `theme-0` to `theme-4` | animation or image | Background of a hardware monitor theme |
| `warning` | animation or image | Background of the warning screen; without it `theme-4` |
| `dashboard` | animation or image | Background of the streamed dashboard |
| `animation-0`, `animation-1` | animation or image | The built-in animations |
| `wallpaper-0` to `wallpaper-5` | animation or image | The built-in wallpapers |
| `warning-icon` (129 x 129), `divider` (621 x 10) | image | Warning screen; drawn at their own size, transparency is kept |

Backgrounds are scaled to fill 720 x 1280 and cut to that shape. If a name is both an
animation and an image, the animation is used.

| Font | Line height | Baseline | Capital height | Use |
|---|---|---|---|---|
| `value-large` | 144 | 130 | 91 | Values with one or two sensors, middle value with three |
| `value-medium` | 122 | 110 | 77 | Upper and lower value with three sensors, middle value of theme 3 |
| `value-small` | 89 | 80 | 56 | Corner values of theme 3 |
| `label-large` | 101 | 85 | 62 | Labels with one or two sensors, middle label with three; dashboard |
| `label-medium` | 84 | 70 | 51 | Upper and lower label with three sensors, middle label of theme 3 |
| `label-small` | 60 | 50 | 36 | Corner labels of theme 3 |

| Colour | Use |
|---|---|
| `label` | Labels |
| `value` | Values |
| `title` | Middle label of theme 3 |

### Images

PNG, JPEG, WebP, BMP or GIF (first picture), up to 8192 x 8192 pixels and 64 MB.

### Fonts

`outline`: a TTF or OTF file. It is drawn at the size where its capitals have the height in
the table. Unit symbols such as `℃` and `㎓` are drawn as one small character, as in the
panel's own fonts, from the font's letters.

`bitmap`: a JSON file with the metrics and a picture with all characters. The grey level of
the picture is the opacity of the text, or its alpha channel if it has one.

```json
{
  "height": 101,
  "baseline": 85,
  "fallback": 63,
  "atlas": "fonts/label.png",
  "glyphs": [
    { "code": 65, "x": 1, "y": 1, "w": 45, "h": 62, "top": 62, "left": 1, "advance": 47 }
  ],
  "kerning": [ { "first": 65, "second": 86, "distance": -4 } ]
}
```

- `height`: line height; `baseline`: rows from the top of the line to the baseline.
- `fallback`: Unicode number of the character drawn for a missing one.
- `atlas`: path of the picture in the pack.
- Glyph: `code` is the Unicode number; `x`, `y`, `w`, `h` its place in the picture; `top` the
  rows from the baseline up to its first row; `left` the columns from the pen to its first
  column; `advance` the columns to the next character.
- `kerning`: added to the space between the characters `first` and `second`.

### Animations

- `avi`: an AVI file with MJPEG video, the format the panel plays. Up to 512 MB. For example:
  `ffmpeg -i in.mp4 -vf "scale=720:1280:force_original_aspect_ratio=increase,crop=720:1280" -an -c:v mjpeg -q:v 4 out.avi`
- `gif`: for short animations. All its pictures are kept in memory, so its size is limited to
  about 100 pictures of 720 x 1280.
- `frames`: a directory of PNG or JPEG files, shown in the order of their names at `fps`
  (0.1 to 240) pictures per second.

Everything of a pack that is kept in memory together can have up to 512 MB: fonts, pictures (4 bytes
for each pixel), AVI files and the pictures of GIFs. What does not fit is reported, and the built-in
assets take its place. The pictures of a `frames` animation do not count.

Animations repeat.
