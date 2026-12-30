<p align="center">
  <img src="docs/ampear-logo.png" alt="AmpEar" width="92" />
</p>

<h1 align="center">AmpEar</h1>

<p align="center">
  <strong>Ultralight retro 2000s-inspired desktop audio player with local-first privacy and a zero-account "Selfish Seed" radio engine.</strong>
</p>

<p align="center">
  <a href="README.md">Español</a> · <strong>English</strong>
  &nbsp;|&nbsp;
  <a href="https://josewcab.github.io/AmpEar/"><strong>🌐 Website & Live Demo</strong></a>
  &nbsp;·&nbsp;
  <a href="https://github.com/Josewcab/AmpEar/releases/latest"><strong>⬇️ Download v1.0.0</strong></a>
  &nbsp;·&nbsp;
  <a href="DISCOVER_ALGORITHM.en.md">📄 Discover Algorithm</a>
  &nbsp;·&nbsp;
  <a href="SKINS_GUIDE.en.md">🎨 Skins Guide</a>
  &nbsp;·&nbsp;
  <a href="LICENSE">⚖️ GPLv3</a>
</p>

A lightweight, minimalist desktop audio player inspired by classic 2000s players with a local-first privacy architecture: play local audio files (`MP3, FLAC, WAV, OGG, M4A, OPUS`) and public web audio links supported by `yt-dlp` **without distractions, accounts, or telemetry**.

Built with **Tauri v2 (Rust)** on the backend and **pure HTML / CSS / JavaScript** (zero frontend frameworks, zero CDNs) on the frontend.

<table align="center">
  <tr>
    <td align="center" width="50%">
      <img src="assets/screenshots/ampear-official-discover.jpg" alt="AmpEar — Official skin and Discover mode" width="340" /><br />
      <sub><strong>Official Skin + 🔥 Discover Mode</strong> (live consensus tags & technical LCD)</sub>
    </td>
    <td align="center" width="50%">
      <img src="assets/screenshots/ampear-classic-eq.jpg" alt="AmpEar — Classic skin and 10-band graphic equalizer" width="340" /><br />
      <sub><strong>Classic Skin + 10-Band Equalizer</strong> (32-bit float Web Audio + live curve)</sub>
    </td>
  </tr>
</table>

---

## Key Features
* **Signature Identity + CSS Skins & Community Skin Packs** (`skins/`): launches with the **`Official`** skin (matte black, Electric Gold `#FDC300`, and Amber Pulse `#FE9400`) alongside *Classic*, *Minimal Dark*, *Retro Amber*, and *Paper Light*. Supports both single-file `.css` skins and **folder Skin Packs** (`skins/<id>/skin.css` + local `assets/` for textures, sprites, transparent PNG cutouts, and local pixel fonts — 100% offline & sandboxed). Drop them into `skins/` and they appear live without restarting.
* **Interactive Onboarding Spotlight Tour (6 languages)**: guided first-run walkthrough (replayable anytime via right-click on the player deck → *View tutorial*) featuring live, zero-network local demos: floating Mini-Bar with 16-bit steel armor FX, live EQ panel, simulated search autocomplete & drag-and-drop, progressive Discover loading, and fire-sweep playlist saving.
* **Curated Music Search + 1-Click Play**: unified search/URL bar powered by a fast native Rust engine (`SearchRanker`) prioritizing `OFFICIAL AUDIO`, ranking by clean modal duration & view counts, offering instant **Add & Play (`▶`)** or **Queue Only (`+`)** buttons, plus terminal-style word-by-word ghost autocomplete (`Tab` / `→` / `↑↓`) from local history.
* **🔥 Discover Mode — Smart Radio Powered by the "Selfish Seed" Graph (`SeedAnchoredGraph` + `artist_radio.rs` + `DiscoverRanker`)**:
  * **"Selfish Seed" Artist Graph (`seed_graph.rs`)**: keeps the initial seed artist `A` immutable and decouples candidate discovery (`A → B → F`) from direct seed validation (`F → A`), preventing transitive genre drift while rewarding reciprocal links (`A↔X`) and verified back-links (`X→A`).
  * **Multi-signal profiling & smooth exponential sampling**: combines peer consensus, Wikidata genre taxonomy, anonymous affinity data (ListenBrainz), and **rank-based smooth exponential sampling** with intrinsic eligibility filtering, adaptive artist cooldown, and a 30-track sliding repetition window.
  * **Automatic clean-audio curation**: runs in **Strict** mode (with live editable `+ tag` pills) or **Free** mode, filters live/acoustic/remix alternates, demotes off-scene external collaborations, resolves clean `- Topic` / `Official Audio` tracks in the background, and saves gems via `♪+` with a 16-bit ember sweep animation.
* **Classic Controls with Modern Ergonomics**: real-history **Shuffle** (`⏮`/`⏭` step accurately through shuffled history), ephemeral **Repeat Track** in the right-click menu (auto-clears on manual track switch), keyboard shortcuts overlay from the AmpEar emblem, and proportional UI scaling.
* **Native OS media keys & Bluetooth controls**: hardware keyboard and Bluetooth headset integration across **Windows SMTC**, **macOS Now Playing**, and pure-Rust **Linux MPRIS2** while minimized.
* **Compact Floating Mini-Player (`272 × 52 px`)**: always-on-top draggable capsule (`PIN` follows all macOS Spaces & fullscreen apps), inherits the active skin, remembers window position, and includes Play/Pause, Prev/Next, animated mini-EQ, and scrolling LCD.
* **Real technical display**: 3-mode clickable LCD clock (*elapsed* / *track remaining* / *playlist remaining*, Shuffle-aware), scrolling marquee, `kbps`, `kHz`, `stereo`, and Canvas spectrum/waveform visualizer.
* **10-band graphic equalizer (`70 Hz` – `16 kHz`)**: `PREAMP`, click-free `ON` bypass, `AUTO` soft anti-clipping limiter, live response curve, pixel-centered L/R balance, and 10 classic presets.
* **Minimalist playlist bar & per-file disk persistence**: vertical skin-styled playlist switcher with `+ New playlist`, unified `⋯` menu (*rename `F2`, duplicate, export, delete*), `🔥 Discover` pill that collapses cleanly to `🔥↻` once active, automatic per-playlist saving in `data/playlists/<Name>.ampear.json`, local audio picker (`⏏`), Pointer drag-and-drop with 8-bit pixel dust, quick Jump-to-File (`JMP` / `J`), and removed-track badges (`SOURCE REMOVED`) with auto-skip.
* **Built-in Official `yt-dlp` Updater**: silent startup check + 1-click update from the statusbar strictly pinned to `github.com/yt-dlp/yt-dlp` with mandatory SHA-256 verification (`SHA2-256SUMS`) and atomic rollback.
* **Automatic 6-language UI & strict privacy**: detects OS language automatically (`es`, `en`, `pt`, `fr`, `de`, `it`) and follows strict local-only privacy rules in [`GEMINI.md`](GEMINI.md) (zero browser cookies, zero telemetry, loopback-only `127.0.0.1` proxy with per-session token and anti-SSRF DNS checks).

---

## Usage & Building

### Development Prerequisites (Windows, Linux & macOS)
* **Node.js** (v20+) and **Rust / Cargo**
* **Linux:** `libwebkit2gtk-4.1-dev`, `libappindicator3-dev`, `librsvg2-dev`, `patchelf`, and GStreamer plugins (`gstreamer1.0-plugins-good`, `gstreamer1.0-plugins-bad`, `gstreamer1.0-libav`)
* **macOS:** Xcode Command Line Tools (`xcode-select --install`)
* **`yt-dlp`:** place the official binary in `bin/yt-dlp/` (`yt-dlp.exe` on Windows, executable `yt-dlp` on Linux/macOS); otherwise falls back to `yt-dlp` on `PATH` (or Homebrew's `/opt/homebrew/bin/yt-dlp` on macOS).

### Commands
```bash
# Development with hot reload (Windows / Linux / macOS)
npm run dev

# Build native bundle for your OS (NSIS on Windows, AppImage/.deb on Linux, .dmg on macOS)
npm run build

# Build self-contained portable package on Windows (dist/AmpEar/AmpEar.exe)
npm run build:portable

# Run Rust backend security & ranking tests
cd src-tauri && cargo test
```

> `npm run build:portable` updates `dist/AmpEar/AmpEar.exe` and `dist/AmpEar/skins/` **without deleting** your playlists (`dist/AmpEar/data/`), local audio (`dist/AmpEar/media/`), or the already Windows-Defender-scanned `dist/AmpEar/bin/yt-dlp/`.

### Creating or Adding Custom Skins & Skin Packs (Human or AI)
Drop a single `.css` file or a **Skin Pack folder** (`skins/<id>/skin.css` + local `assets/` + optional `skin.json`) into `skins/` and open the skin selector — it appears live with **no restart required**.

See the complete human + AI specification in [`SKINS_GUIDE.en.md`](SKINS_GUIDE.en.md) (Spanish: [`SKINS_GUIDE.md`](SKINS_GUIDE.md)), including Skin Packs with local images/fonts, all CSS variables, DOM selectors, strict security rules, starter template, and ready-to-use AI prompt.

---

## Updating AmpEar and Its Libraries

AmpEar is decoupled so you can keep up with YouTube changes **without recompiling the executable**.

### 1. Updating `yt-dlp` (whenever YouTube changes extraction)
All YouTube / portal extraction logic lives outside `AmpEar.exe`, inside `bin/yt-dlp/`. **No Rust rebuild is needed.**

* **Recommended (built-in official updater):** click the `yt-dlp` badge in the bottom-right statusbar (or right-click → *Update yt-dlp engine*). AmpEar downloads strictly from `github.com/yt-dlp/yt-dlp`, verifies the **SHA-256** digest against official `SHA2-256SUMS`, and hot-swaps the binary atomically without restarting.
* **CLI self-update (`yt-dlp -U`):**
  ```powershell
  # Portable build:
  .\dist\AmpEar\bin\yt-dlp\yt-dlp.exe -U

  # Development folder:
  .\bin\yt-dlp\yt-dlp.exe -U
  ```
* **Manual replacement:** download the official binary from `https://github.com/yt-dlp/yt-dlp/releases` and replace it inside `bin/yt-dlp/`. Your playlists in `data/playlists/*.ampear.json` and settings in `data/settings.json` stay untouched.

### 2. Updating Rust & Tauri Dependencies (periodic maintenance)
Rust crates (`tauri`, `axum`, `reqwest`, `tokio`, `serde`, `url`) are independent of YouTube changes; update them periodically for security patches:

```powershell
cd src-tauri
cargo update
cargo test
cd ..
npm update
npm audit
npm run build:portable
```

---

## Technical Specification: "Discover" Engine (*Selfish Seed Radio*)

Conventional zero-account song radios drift toward unrelated viral hits or noisy uploads within a few hops because they treat artist similarity as transitive ($A \to B \to F \implies A \sim F$). To solve this without accounts, behavioral profiling, or neural recommenders, AmpEar implements a deterministic Rust engine built on five pillars:

1. **"Selfish Seed" Artist Graph ([`seed_graph.rs`](src-tauri/src/seed_graph.rs)):** keeps seed $A$ immutable, decouples multi-depth candidate discovery ($A \to B \to F$) from direct seed validation ($F \to A$), and prunes `NoDirectEdge` nodes so drift chains terminate immediately.
2. **Zero-Account Multi-Source Taxonomic Consensus ([`tag_providers.rs`](src-tauri/src/tag_providers.rs), [`discover_ranker.rs`](src-tauri/src/discover_ranker.rs)):** fuses Wikidata (`P136`/`P434`), MusicBrainz, iTunes, and peer consensus while strictly separating `own_tags` from `neighborhood_tags`, pruning foreign umbrellas, and guarding sprawling genre lists (*tail matches*).
3. **Depth-Free Agnostic Artist Ranker & Viral Correction ([`artist_radio.rs`](src-tauri/src/artist_radio.rs)):** scores each artist via $\text{Score}(x) = G(x) + A(x) + C(x) + S(x)$ with smooth logarithmic audience scaling, same-unit single-viral-hit correction (`correct_viral_audience`), diminishing-returns weighted consensus, and a mega-hub outlier guard.
4. **Smooth Exponential Rank Sampling & Clean Track Curation:** applies an intrinsic eligibility gate before sampling with $w(i) = \exp(-i / \max(8, 0.30 N)) / (1 + 0.5 \cdot \text{played}_{30})$, adaptive recency cooldown, and automatic demotion of live/acoustic/club-remix alternates and off-scene guest collaborations.
5. **Reproducible Verification:** every invariant and scoring rule is covered by deterministic offline unit tests (`cargo test`).

> 📄 **Full technical specification (formulas, formal invariants, diagrams, design trade-offs, and test traceability):** [**`DISCOVER_ALGORITHM.en.md`**](DISCOVER_ALGORITHM.en.md) ([Versión en español](DISCOVER_ALGORITHM.md)) · **Citation metadata:** [`CITATION.cff`](CITATION.cff).

---

## Audio Loading & Playback Architecture (Reference for Future Extractors)

If `yt-dlp` ever needs to be swapped for another extractor or native library, the pipeline is decoupled into **4 independent stages**:

```text
[User URL]
      │
      ▼
1. Search, Discover & Playlist listing (lib.rs + youtube.rs + search_ranker.rs + seed_graph.rs + artist_radio.rs + discover_ranker.rs)
   ├─ Curated music search ──────────────────────────► youtube.rs (/youtubei/v1/search) + SearchRanker
   ├─ Discover smart radio ──────────────────────────► SeedAnchoredGraph + artist_radio.rs (YTM/Wikidata/LB) + DiscoverRanker
   ├─ Public YouTube playlists (PL/OLAK/UU/FL) ──────► youtube.rs (/youtubei/v1/browse, ~250 ms)
   └─ Other URLs / single videos / fallback ─────────► ytdlp.rs (--flat-playlist --dump-single-json)
      │
      ▼
2. Audio candidate extraction (ytdlp.rs -> Vec<ResolvedAudio>)
   └─ Runs yt-dlp without a shell using modular profiles (`EXTRACTION_PROFILES`):
      • `fast_no_js` (primary): `--no-js-runtimes` (~1.7 s, 128–160 kbps AAC/Opus, zero Node/Deno needed).
      • `default_js_fallback` (automatic fallback): yt-dlp's default clients/runtime if the primary profile fails.
      │
      ▼
3. Anti-SSRF validation + Start/Tail probing (lib.rs + proxy.rs)
   ├─ Validates https:// scheme + DNS against private/loopback IPs (security.rs).
   ├─ Probes bytes=0-1 and bytes=(total-2)-(total-1) on every stream > 64 B (probe_stream_full)
   │  and short-circuits 403 clients to escalate to fallback profiles immediately.
   └─ Retries across profiles automatically and performs a 1-step cache-busting retry if playback fails.
      │
      ▼
4. Loopback 127.0.0.1 Proxy + Web Audio API Graph (proxy.rs -> src/app.js)
   ├─ Axum proxy bound strictly to 127.0.0.1:<port> with random per-session token:
   │  • GET /stream/<token>/<id> (remote)
   │  • GET /local/<token>/<file> (confined to media/)
   │  • GET /skin/<token>/<skin_id>/<asset> (sandboxed local Skin Pack images & fonts)
   ├─ Bounds Range requests to 1 MB chunks for googlevideo.com (prevents 403 & throttling)
   │  over forced IPv4 (matching yt-dlp --force-ipv4) with strict CORS headers.
   └─ <audio crossorigin="anonymous"> feeds Web Audio API (32-bit float):
      Source -> Preamp (Gain) -> 10x EQ (BiquadFilter) -> Limiter (DynamicsCompressor)
      -> Balance (StereoPanner) -> Analyser (Visualizer) -> Output
```

### Swapping `yt-dlp` for Another Extractor
`proxy.rs`, `security.rs`, `storage.rs`, and the entire frontend (`src/`) **do not depend on `yt-dlp`**. Any new provider only needs to return `ResolvedAudio` from `src-tauri/src/ytdlp.rs`:

```rust
pub struct ResolvedAudio {
    pub format_id: String,              // Format ID (e.g. "140", "251")
    pub client_tag: String,             // Client/source label for perf logs
    pub stream_url: Url,                // Direct HTTPS audio stream URL
    pub headers: Vec<(String, String)>, // Safe required headers (User-Agent, etc.)
    pub content_type: String,           // WebView2-playable MIME (audio/mp4, audio/webm, audio/mpeg...)
    pub bitrate: Option<u32>,           // Bitrate in kbps for the LCD display
    pub title: String,
    pub artist: String,
    pub duration: Option<f64>,
}
```

### Critical Technical Invariants to Preserve
1. **Matching IP stack (IPv4/IPv6)**: YouTube binds `googlevideo.com` stream URLs to the IP address used during extraction. Extractor and proxy (`reqwest`) must always use the same IP family (currently both force **IPv4**).
2. **Bounded `Range` chunks (`Range: bytes=N-M`)**: open-ended ranges (`bytes=0-`) trigger `403` or throttling on some nodes; `proxy.rs` bounds them to 1 MB chunks clamped to `total_len`.
3. **Start & tail probing (`probe_stream_full`)**: checking only `bytes=0-1` is not enough because some YouTube clients serve the first 1 MB and fail with `403` afterward. Probing the last 2 bytes ensures full-length playback.
4. **On-demand resolution + short cache**: direct URLs expire after a few hours; `app.js` caches them for 20 minutes, prefetches only the next track after 1.5 s of stable playback, and evicts entries on error.
5. **Performance diagnostics**: extraction, `start`/`tail` probes, proxy TTFB, and UI timings are logged to `data/perf.log` (auto-rotated at 512 KB).

### Future-Proof YouTube Resilience & Zero-Telemetry Diagnostic Strategy
YouTube periodically tightens anti-scraping policies (clients, PO tokens, or JS challenges). AmpEar is architected to detect and adapt quickly **without ever phoning home or collecting telemetry**:

1. **Modular extraction profiles (`EXTRACTION_PROFILES` in `src-tauri/src/ytdlp.rs`)**:
   - **Primary (`fast_no_js`)**: runs `--no-js-runtimes` (~1.7 s, 128–160 kbps AAC/Opus, zero Node/Deno needed on user machines).
   - **Automatic fallback (`default_js_fallback`)**: automatically escalates to `yt-dlp`'s default clients/runtime if the primary profile fails or hits `403`.
2. **Drop-in local JS runtime hook (`bin/js/`)**:
   - `storage.rs` automatically detects `bin/js/deno.exe`, `bin/js/qjs.exe` (QuickJS), or `bin/js/node.exe` inside AmpEar's confined folder and passes `--js-runtimes <kind>:<path>` to `yt-dlp` during fallback.
   - No JS runtime is bundled today to keep the installer lean (~21 MB); if YouTube ever requires JS across all clients, simply drop `qjs.exe` or `deno.exe` into `bin/js/` and include it in `bundle.resources` without rewriting Rust code.
3. **Policy-change alert + 1-click anonymous diagnostic**:
   - When all profiles fail due to `403`, missing JS runtime, or YouTube verification, the backend logs `[extract.policy_alert]` to `data/perf.log` and the UI displays a localized alert with a **"Copy diagnostic"** button that copies a 100% anonymous 1-line summary (AmpEar version, `yt-dlp` version, `js` status, reason, and tried profiles — zero URLs or personal data) ready to share on GitHub Issues or Releases.

---

## License, Brand & Disclaimer

* **Source code license:** released under the **GNU General Public License v3.0 or later** ([`GPL-3.0-or-later`](LICENSE), `Copyright (C) 2026 AmaruDev` — [github.com/Josewcab](https://github.com/Josewcab)). Any distributed modification or derivative work must remain free software under the same license and make its complete source code available.
* **Brand & visual identity notice:** the **AmpEar** name, logos, and brand assets (`assets/logo.png`, `assets/brand/*`, `src/ampear-logo*.png`, and `src-tauri/icons/*`) remain reserved by the author and are **not covered by the source code license**. Any public fork or redistributed derivative must use its own distinct name, icon, and visual identity.
* **Disclaimer:** AmpEar is an independent open-source project inspired by classic late-1990s/2000s desktop audio players. **It is not affiliated with, endorsed by, or associated with YouTube / Google or any other third-party software or hardware brand.** All visual assets, icons, and source code are original.
