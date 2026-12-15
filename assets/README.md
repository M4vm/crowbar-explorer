# App icon

A flat orange folder with a thick red crowbar in front of it, set apart by a
cut-out gap.

| File | What it is |
|---|---|
| `icon.svg` | Source for 32 px and up. |
| `icon-small.svg` | Source for 16-24 px: the same picture, thicker lines, no fine detail. |
| `icon-256.png` | 256 px render; the window icon on every platform (`crates/app/src/window_icon.rs`). |
| `crowbar.ico` | 16, 20, 24, 32, 40, 48, 64, 96, 128, 256 px. Built into `crowbar.exe` by `crates/app/build.rs`; also the installer's icon. |

The title bar draws `icon-small.svg` up to 24 px and `icon.svg` above; the
README's logo is `icon-256.png`.

To regenerate after editing an SVG: render each size to PNG with any SVG
renderer, then pack them, for example with Pillow:

```python
from PIL import Image
small = [Image.open(f"icon-small-{s}.png") for s in (16, 20, 24)]
big = [Image.open(f"icon-{s}.png") for s in (32, 40, 48, 64, 96, 128, 256)]
imgs = small + big
imgs[-1].save("crowbar.ico", sizes=[i.size for i in imgs], append_images=imgs[:-1])
```
