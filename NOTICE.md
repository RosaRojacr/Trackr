# Third-party source and dependency notices

This index identifies notice locations; it is not a first-party license, a grant of redistribution rights or approval of any artifact. Keep the applicable upstream license, copyright and attribution files with their components.

- The two Cargo lockfiles and each `vendor/` crate's `Cargo.toml` and `.cargo-checksum.json` identify the Rust dependency versions and source witnesses. Consult the license and notice files carried in each crate, including its bundled code, data and fonts. The local Crossterm and Ratatui adaptations retain their upstream license files.
- The vendored Ratatui 0.29 terminal adaptation adds `Terminal::try_draw_with_clear`. Trackr decides whether a synchronized SIXEL frame must clear after laying out the scene, then Ratatui invalidates only its previous buffer before flushing the current frame. Ordinary `try_draw` keeps its upstream diff behavior. The base file is pinned by `e355abc8cf7c8e0a79fb1b31ae4fdd7be924b233e45341b31fd988eeb89e97f2`; the adapted source is `04cd6621ddf21bfdfa8d2f7b262698a0f21a01415d334889bc82cb86c459812a`. The Cargo per-file witness describes the adapted bytes, not a new upstream package.
- The [Herdr v0.8.0 manifest](native/herdr-workspace.json) identifies two Trackr modifications: apply the workspace patch first, then its native guard overlay. Keep the [Herdr Apache 2.0 license](native/LICENSE-Herdr) with them.
- The [Oh My Pi manifest](native/omp-integrated.json) identifies the integrated v18.22.1 patch and, separately, four historical v18.2.6 patches. Do not stack the historical patches on the current version. Both upstream revisions carry the same [OMP MIT license and copyright notices](native/LICENSE-OMP).
- The [Trackr MIT license](LICENSE) covers Trackr-authored patch additions. Upstream patch context retains its original terms. These notices do not cover every dependency of a separately built native executable.
- The selected sources include adapted editor code, icon geometry and font fixtures. Keep the asset-specific notices below in addition to crate-level notices.
- [The Python adapter manifest](pyproject.toml) and [`uv.lock`](uv.lock) identify the Python dependency selection. Wheels and other standalone dependency distributions carry their own notices; the lock is not a notice payload or evidence of a qualified artifact.

## Vendored crates with notices under other names or directories

- `r-efi` 6.0.0: retain [`vendor/r-efi/AUTHORS`](vendor/r-efi/AUTHORS). It contains the copyright notices, MIT grant, Apache and LGPL notices, and contributor list. The file matches the [pinned upstream source](https://github.com/r-efi/r-efi/blob/7e1b0322d31d625f81a5656096330934f9cd835d/AUTHORS).
- `winapi-i686-pc-windows-gnu` and `winapi-x86_64-pc-windows-gnu` 0.4.0: the published crates declare `MIT/Apache-2.0` and omit standalone license files. Their Rust source headers retain the winapi-rs attribution. Keep [`LICENSE-MIT`](vendor/winapi/LICENSE-MIT) and [`LICENSE-APACHE`](vendor/winapi/LICENSE-APACHE) with these crates. These are the same texts carried in the upstream [i686](https://github.com/retep998/winapi-rs/tree/796a8e6c2971dc2ff1bcff166e6671284f9b5b6b/i686) and [x86_64](https://github.com/retep998/winapi-rs/tree/796a8e6c2971dc2ff1bcff166e6671284f9b5b6b/x86_64) directories after the [upstream packaging fix](https://github.com/retep998/winapi-rs/commit/fa4e2c5a6dc495c71e6031bdde2e52870ebf6fdf). The proposed source tree includes their Windows import libraries even for a Linux-only build; do not exclude that content from distribution review.

## Code and artwork embedded in Trackr

- Oh My Pi's [MIT license](https://github.com/can1357/oh-my-pi/blob/276169d5168bbbb8196ca090661296fb5a23721a/LICENSE) applies to the adapted portions of the [browser composer](rust/static/image-composer.js), [image importer](rust/src/task_images.rs), [terminal composer](rust/src/bin/tui/composer.rs) and [terminal editor input](rust/src/bin/tui/input.rs). Each carries the copyright, permission and warranty text.
- Lucide artwork appears as SVG in the [browser header](rust/static/index.html), geometry in the [terminal renderer](rust/src/bin/tui/tab_raster.rs), and raster images in the [OMP questions extension](rust/assets/omp_questions.ts). Keep the ISC notice in each source. The [upstream license](https://github.com/lucide-icons/lucide/blob/e715245d62667c800e7f54c94b1b023692e900a3/LICENSE) also lists the Feather-derived icons covered by an additional MIT notice; the coffee, keyboard, bot and square rotation icons named in these sources are not on that list.

## Font data in the vendored source tree

These files are part of the proposed source distribution even if they are used only by an upstream example or test. A crate's license expression does not replace the font's notices.

- `cosmic-text/fonts`: retain the [Fira Mono](vendor/cosmic-text/fonts/FiraMono-LICENSE), [Inter](vendor/cosmic-text/fonts/Inter-LICENSE) and [Noto Sans](vendor/cosmic-text/fonts/NotoSans-LICENSE) OFL 1.1 notices. Preserve the fonts' embedded attributions too: the Noto Sans Hebrew file credits the Noto Project Authors, not just the Google copyright in the accompanying license file.
- `fontdb/tests/fonts/Tuffy.ttf`: keep its [public-domain dedication and fallback grant](vendor/fontdb/tests/fonts/LICENSE.txt).
- `ttf-parser/tests/fonts/colr_1.ttf` and `colr_1_variable.ttf`: keep their [Apache 2.0 license](vendor/ttf-parser/tests/fonts/colr_1_LICENSE).
- Both vendored `ttf-parser` versions carry the same three other binary fixtures: `examples/wasm/TTC.ttc`, `tests/fonts/demo.ttf`, and `tests/fonts/bitmap.otb`. The collection embeds a FontTools attribution and a license URL. The [custom demo font](https://github.com/harfbuzz/ttf-parser/commit/732315bc02945638f2d93142e2144df1ede0f6a6) has no name table; the [bitmap fixture](https://github.com/harfbuzz/ttf-parser/commit/a3eb0880827879d7be8b86c8c4ebd1ed56a5e521) has no embedded license statement. Preserve the files and the crate notices; do not treat the absence of an embedded grant as a public-domain declaration.

First-party terms and third-party notice completeness require review of the exact proposed artifact before redistribution.
