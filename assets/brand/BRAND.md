# AmpEar — Brand Assets & Color System

Official visual identity assets for **AmpEar** (`Josewcab/AmpEar`).

> **Brand & Trademark Notice:** `Copyright (C) 2026 AmaruDev` ([github.com/Josewcab](https://github.com/Josewcab)). The **AmpEar** name, logos, and visual brand assets in this directory (`assets/logo.png`, `assets/brand/*`, `src/ampear-logo*.png`, and `src-tauri/icons/*`) are reserved by the author and are **not** covered by the source code GPLv3 license. Forks or derivative builds must use their own distinct name and icons.

## Official Color Palette

| Role | Name | Hex | RGB | Suggested Usage |
| :--- | :--- | :--- | :--- | :--- |
| Primary Surface | **Matte Black** | `#000000` | `rgb(0, 0, 0)` | Player chassis, dark backgrounds, high-contrast LCD |
| Primary Accent | **Electric Gold** | `#FDC300` | `rgb(253, 195, 0)` | Active highlights, lightning emblem, primary meter bars |
| Secondary Accent | **Amber Pulse** | `#FE9400` | `rgb(254, 148, 0)` | Hover states, Discover accents, outer bevel glow, equalizer peaks |
| Neutral Surface | **Studio Off-White** | `#F1F1F1` | `rgb(241, 241, 241)` | Light-mode documentation, contrast text on dark surfaces |

## Asset Inventory

### Production App Icons (generated from `assets/logo.png`)
- [`assets/logo.png`](../logo.png) — Master `1024×1024` transparent RGBA PNG (3D translucent amber squircle with matte-black earbuds & glowing electric bolt).
- `src-tauri/icons/` — Native Windows `.ico`, macOS `.icns`, and Linux/Tauri PNGs (`32`, `64`, `128`, `128@2x`, `icon.png`). Regenerate anytime via `npm run update:logo`.
- `src/ampear-logo.png` — `256×256` transparent PNG used inside the desktop player UI.
- `docs/ampear-logo.png` — `256×256` transparent PNG used for GitHub Pages header, footer, and favicon.

### Brand Source & Variations (`assets/brand/`)
- [`master-icon-source.jpg`](./master-icon-source.jpg) — Original `1024×1024` master icon artwork.
- [`icon-variations.jpg`](./icon-variations.jpg) — Full iconography sheet (3D glossy, flat gold/black, monochrome dark, monochrome light, taskbar size preview).
- [`icon-flat.png`](./icon-flat.png) — Clean `512×512` transparent PNG cutout of the flat Electric Gold / Matte Black icon (ideal for small sizes, favicons, badges, and flat themes).
- [`icon-mono-dark.png`](./icon-mono-dark.png) — Clean `512×512` transparent monochrome black emblem (for light backgrounds / docs).
- [`icon-mono-light.png`](./icon-mono-light.png) — Clean `512×512` transparent monochrome white emblem (for dark backgrounds / tray icons).
- [`style-guide.jpg`](./style-guide.jpg) — Color palette, matte-black/amber player bar reference (future official `AmpEar` skin inspiration), and diagonal brand pattern.
- [`presentation-banner.jpg`](./presentation-banner.jpg) — Dark textured presentation/social banner with amber equalizer spectrum.
- [`letterhead.jpg`](./letterhead.jpg) — Clean letterhead template for documentation or PDFs.
