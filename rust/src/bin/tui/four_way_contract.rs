use super::*;
fn project_frozen(
    source_pixels: &[u16],
    source: Rect,
    output: &mut [u16],
    output_rect: Rect,
    physical_clip: Rect,
    transform: GraphTransform,
    metrics: Metrics,
    density: i32,
    palette: &mut Palette,
    background: [u8; 3],
) {
    let source_width = usize::from(source.width) * metrics.width as usize * density as usize;
    let source_height = usize::from(source.height) * metrics.height as usize * density as usize;
    let output_width = usize::from(output_rect.width) * metrics.width as usize;
    let viewport_width = usize::from(transform.viewport.width) * metrics.width as usize;
    let viewport_height = usize::from(transform.viewport.height) * metrics.height as usize;
    let left = usize::from(physical_clip.x - transform.viewport.x) * metrics.width as usize;
    let top = usize::from(physical_clip.y - transform.viewport.y) * metrics.height as usize;
    let right = usize::from(physical_clip.right() - transform.viewport.x) * metrics.width as usize;
    let bottom =
        usize::from(physical_clip.bottom() - transform.viewport.y) * metrics.height as usize;
    let output_left = usize::from(physical_clip.x - output_rect.x) * metrics.width as usize;
    let output_top = usize::from(physical_clip.y - output_rect.y) * metrics.height as usize;
    let origin_x = transform.offset_x * f64::from(metrics.width);
    let origin_y = transform.offset_y * f64::from(metrics.height);
    if transform.scale == f64::from(density) && origin_x.fract() == 0.0 && origin_y.fract() == 0.0 {
        let source_x =
            origin_x as i64 + i64::from(source.x) * i64::from(metrics.width) * i64::from(density);
        let source_y =
            origin_y as i64 + i64::from(source.y) * i64::from(metrics.height) * i64::from(density);
        for y in top..bottom {
            let sy = y as i64 - source_y;
            if !(0..source_height as i64).contains(&sy) {
                continue;
            }
            let start = (left as i64).max(source_x).min(right as i64) as usize;
            let end = (right as i64)
                .min(source_x + source_width as i64)
                .max(start as i64) as usize;
            let destination = (output_top + y - top) * output_width + output_left;
            for x in start..end {
                let color =
                    source_pixels[sy as usize * source_width + (x as i64 - source_x) as usize];
                if color != 0 {
                    output[destination + x - left] = color;
                }
            }
        }
        return;
    }
    let background = background.map(|channel| f64::from(channel) * 100.0 / 255.0);
    let step = f64::from(density) / transform.scale;
    let weight_scale = 1.0 / (step * step);
    // X footprints are identical on every row. Precompute only their geometry;
    // keep pixel accumulation and palette allocation in the original row order.
    let columns: Vec<_> = (0..viewport_width)
        .map(|x| {
            let sx = (x as f64 - origin_x) * step
                - f64::from(source.x) * f64::from(metrics.width) * f64::from(density);
            (
                sx,
                (sx.floor() as i32).max(0),
                ((sx + step).ceil() as i32).min(source_width as i32),
            )
        })
        .collect();
    for y in 0..viewport_height {
        let sy = (y as f64 - origin_y) * step
            - f64::from(source.y) * f64::from(metrics.height) * f64::from(density);
        for (x, &(sx, start, end)) in columns.iter().enumerate() {
            let mut solid = [0.0; 3];
            let mut glow = [0.0; 3];
            let mut coverage = 0.0;
            let mut first = 0;
            let mut mixed = false;
            for py in
                (sy.floor() as i32).max(0)..((sy + step).ceil() as i32).min(source_height as i32)
            {
                let wy = ((sy + step).min(f64::from(py + 1)) - sy.max(f64::from(py))).max(0.0);
                for px in start..end {
                    let color = source_pixels[py as usize * source_width + px as usize];
                    if color == 0 {
                        continue;
                    }
                    let wx = ((sx + step).min(f64::from(px + 1)) - sx.max(f64::from(px))).max(0.0);
                    let weight = wx * wy * weight_scale;
                    if first == 0 {
                        first = color;
                    } else if color != first && !mixed {
                        // Most footprints are transparent or one flat ink.
                        // Only fetch/mix palette channels at actual boundaries.
                        for channel in 0..3 {
                            solid[channel] =
                                f64::from(palette.colors[first as usize - 1][channel]) * coverage;
                            glow[channel] =
                                f64::from(palette.glow[first as usize - 1][channel]) * coverage;
                        }
                        mixed = true;
                    }
                    coverage += weight;
                    if mixed {
                        for channel in 0..3 {
                            solid[channel] +=
                                f64::from(palette.colors[color as usize - 1][channel]) * weight;
                            glow[channel] +=
                                f64::from(palette.glow[color as usize - 1][channel]) * weight;
                        }
                    }
                }
            }
            if coverage <= 1e-9 {
                continue;
            }
            let color = if !mixed && coverage >= 1.0 - 1e-9 {
                first
            } else {
                if !mixed {
                    for channel in 0..3 {
                        solid[channel] =
                            f64::from(palette.colors[first as usize - 1][channel]) * coverage;
                        glow[channel] =
                            f64::from(palette.glow[first as usize - 1][channel]) * coverage;
                    }
                }
                let solid = std::array::from_fn(|channel| {
                    (solid[channel] + background[channel] * (1.0 - coverage).max(0.0))
                        .round()
                        .clamp(0.0, 100.0) as u8
                });
                let glow = glow.map(|channel| channel.round().clamp(0.0, 100.0) as u8);
                palette.mixed(solid, glow)
            };
            if (left..right).contains(&x) && (top..bottom).contains(&y) {
                output[(output_top + y - top) * output_width + output_left + x - left] = color;
            }
        }
    }
}

#[test]
fn large_projection_is_exact_across_scales_clipping_and_palette_saturation() {
    let metrics = Metrics {
        width: 3,
        height: 3,
    };
    let viewport = Rect::new(0, 0, 257, 193);
    let source = Rect::new(0, 0, 360, 270);
    for scale in [0.25_f64, 0.875, 1.125, 2.25] {
        let density = scale.ceil() as i32;
        let width = source.width as usize * 3 * density as usize;
        let height = source.height as usize * 3 * density as usize;
        let pixels: Vec<u16> = (0..width * height)
            .map(|i| {
                if (i / width + i % width) % 11 < 3 {
                    0
                } else {
                    1 + ((i % width / 5 + i / width / 7) % 7) as u16
                }
            })
            .collect();
        for saturated in [false, true] {
            let seed = || {
                let mut p = Palette::default();
                for i in 0..if saturated { 256 } else { 8 } {
                    p.mixed(
                        [(i % 101) as u8, (i / 101) as u8, ((i * 37) % 101) as u8],
                        [0, ((i * 53) % 101) as u8, 0],
                    );
                }
                p
            };
            for clip in [viewport, Rect::new(11, 13, 199, 157)] {
                let transform = GraphTransform {
                    viewport,
                    scale,
                    offset_x: -2.375,
                    offset_y: 1.125,
                };
                let mut actual =
                    vec![1; viewport.width as usize * 3 * viewport.height as usize * 3];
                let mut expected = actual.clone();
                let mut ap = seed();
                let mut ep = seed();
                super::tests::with_project_worker_start_limit(usize::MAX, || {
                    project(
                        &pixels,
                        source,
                        &mut actual,
                        viewport,
                        clip,
                        transform,
                        metrics,
                        density,
                        &mut ap,
                        [11, 17, 23],
                        None,
                    );
                });
                project_frozen(
                    &pixels,
                    source,
                    &mut expected,
                    viewport,
                    clip,
                    transform,
                    metrics,
                    density,
                    &mut ep,
                    [11, 17, 23],
                );
                assert_eq!(
                    actual, expected,
                    "scale={scale}, clip={clip:?}, saturated={saturated}"
                );
                assert_eq!(ap.colors, ep.colors);
                assert_eq!(ap.glow, ep.glow);
                assert_eq!(ap.indices, ep.indices);
            }
        }
    }
}

#[test]
fn sparse_projection_preserves_edge_taps_palette_order_and_reused_stripes() {
    let metrics = Metrics {
        width: 1,
        height: 1,
    };
    let viewport = Rect::new(7, 9, 512, 640);
    let source = Rect::new(2, 3, 540, 700);
    let output_rect = Rect::new(3, 4, 520, 650);
    for scale in [0.25_f64, 0.875, 1.125, 2.25] {
        let density = scale.ceil() as i32;
        let width = usize::from(source.width) * density as usize;
        let height = usize::from(source.height) * density as usize;
        let mut pixels = vec![0; width * height];
        // Narrow glowing/solid bands, disjoint taps, interior holes and wholly
        // empty rows. Later stripes must not reuse earlier stripe ink.
        for y in 0..32 * density as usize {
            for x in 17 * density as usize..63 * density as usize {
                if (x + y) % 5 != 0 {
                    pixels[y * width + x] = 1 + ((x + 3 * y) % 7) as u16;
                }
            }
        }
        for y in [0, 81, 127, 255, 511, height - 1] {
            for x in [0, 1, width / 2, width - 1] {
                pixels[y * width + x] = 1 + ((x + y) % 7) as u16;
            }
        }
        let later_y = (520.0 * f64::from(density) / scale) as usize;
        if later_y < height {
            pixels[later_y * width + width / 2] = 4;
        }
        let transform = GraphTransform {
            viewport,
            scale,
            offset_x: -f64::from(source.x) * scale + 0.375,
            offset_y: -f64::from(source.y) * scale - 0.125,
        };
        for saturated in [false, true] {
            let seed = || {
                let mut palette = Palette::default();
                // A nonzero index matching the terminal background still
                // overwrites existing output and participates in filtering.
                palette.mixed([20, 40, 60], [0; 3]);
                for i in 1..if saturated { 256 } else { 8 } {
                    palette.mixed(
                        [(i % 101) as u8, (i / 101) as u8, ((i * 37) % 101) as u8],
                        [0, ((i * 53) % 101) as u8, 0],
                    );
                }
                palette
            };
            for clip in [viewport, Rect::new(23, 17, 400, 610)] {
                let mut expected =
                    vec![7; usize::from(output_rect.width) * usize::from(output_rect.height)];
                let mut expected_palette = seed();
                project_frozen(
                    &pixels,
                    source,
                    &mut expected,
                    output_rect,
                    clip,
                    transform,
                    metrics,
                    density,
                    &mut expected_palette,
                    [51, 102, 153],
                );
                for workers in [0, usize::MAX] {
                    let mut actual =
                        vec![7; usize::from(output_rect.width) * usize::from(output_rect.height)];
                    let mut actual_palette = seed();
                    super::tests::with_project_worker_start_limit(workers, || {
                        project(
                            &pixels,
                            source,
                            &mut actual,
                            output_rect,
                            clip,
                            transform,
                            metrics,
                            density,
                            &mut actual_palette,
                            [51, 102, 153],
                            None,
                        );
                    });
                    assert_eq!(
                        actual, expected,
                        "scale={scale}, clip={clip:?}, saturated={saturated}, workers={workers}"
                    );
                    assert_eq!(actual_palette.colors, expected_palette.colors);
                    assert_eq!(actual_palette.glow, expected_palette.glow);
                    assert_eq!(actual_palette.definitions, expected_palette.definitions);
                    assert_eq!(actual_palette.indices, expected_palette.indices);
                }
            }
        }
    }
}

#[test]
fn empty_projection_preserves_existing_composition_and_palette() {
    let metrics = Metrics {
        width: 2,
        height: 3,
    };
    let viewport = Rect::new(4, 3, 20, 12);
    let source = Rect::new(1, 2, 32, 24);
    let original: Vec<_> = (0..20 * 2 * 12 * 3).map(|i| (i % 2) as u16).collect();
    for scale in [0.25_f64, 1.0, 1.5, 3.0] {
        let density = scale.ceil() as i32;
        let pixels = vec![0; 32 * 2 * 24 * 3 * (density * density) as usize];
        let mut output = original.clone();
        let mut palette = Palette::default();
        palette.mixed([20, 40, 60], [0, 5, 0]);
        let colors = palette.colors.clone();
        let glows = palette.glow.clone();
        let definitions = palette.definitions.clone();
        let indices = palette.indices.clone();
        project(
            &pixels,
            source,
            &mut output,
            viewport,
            viewport,
            GraphTransform {
                viewport,
                scale,
                offset_x: 0.125,
                offset_y: -0.375,
            },
            metrics,
            density,
            &mut palette,
            [51, 102, 153],
            None,
        );
        assert_eq!(output, original);
        assert_eq!(palette.colors, colors);
        assert_eq!(palette.glow, glows);
        assert_eq!(palette.definitions, definitions);
        assert_eq!(palette.indices, indices);
    }
}

#[test]
fn palette_matches_frozen_mapping_through_saturation_and_memo_limit() {
    fn reference(
        p: &mut Palette,
        memo: &mut HashMap<([u8; 3], [u8; 3]), u16>,
        solid: [u8; 3],
        glow: [u8; 3],
    ) -> u16 {
        if let Some(&index) = memo.get(&(solid, glow)) {
            return index;
        }
        let index = if p.colors.len() == 256 {
            p.colors
                .iter()
                .zip(&p.glow)
                .enumerate()
                .filter(|(i, _)| *i < p.header_filled || *i >= p.header_limit)
                .filter(|(i, _)| p.definitions.get(*i).copied().flatten().is_none())
                .min_by_key(|(_, (a, b))| {
                    a.iter()
                        .zip(solid)
                        .chain(b.iter().zip(glow))
                        .map(|(&x, y)| (i32::from(x) - i32::from(y)).pow(2))
                        .sum::<i32>()
                })
                .map_or(1, |(i, _)| i as u16 + 1)
        } else {
            p.colors.push(solid);
            p.glow.push(glow);
            p.definitions.push(None);
            p.colors.len() as u16
        };
        if memo.len() < 16384 {
            memo.insert((solid, glow), index);
        }
        index
    }
    for reserve in [false, true] {
        let mut actual = Palette::default();
        let mut expected = Palette::default();
        let mut memo = HashMap::new();
        for i in 0..2 {
            let c = [i * 100; 3];
            assert_eq!(
                actual.mixed(c, [0; 3]),
                reference(&mut expected, &mut memo, c, [0; 3])
            );
        }
        if reserve {
            for p in [&mut actual, &mut expected] {
                p.header_filled = 2;
                p.header_limit = 192;
                p.colors.resize(192, [0; 3]);
                p.glow.resize(192, [0; 3]);
                p.definitions.resize(192, None);
            }
        }
        let mut state = 0x12345678u64;
        for i in 0..18000 {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            let bytes = state.to_le_bytes();
            let solid = [bytes[0] % 101, bytes[1] % 101, bytes[2] % 101];
            let glow = [bytes[3] % 101, bytes[4] % 101, bytes[5] % 101];
            assert_eq!(
                actual.mixed(solid, glow),
                reference(&mut expected, &mut memo, solid, glow),
                "request={i}, reserved={reserve}"
            );
        }
        assert_eq!(actual.colors, expected.colors);
        assert_eq!(actual.glow, expected.glow);
        actual.clear();
        assert_eq!(actual.mixed([1, 2, 3], [4, 5, 6]), 1);
    }
}

#[test]
fn wide_viewport_keeps_exact_bounded_fallback() {
    let metrics = Metrics {
        width: 10,
        height: 1,
    };
    let viewport = Rect::new(0, 0, 10000, 3);
    let source = Rect::new(0, 0, 10020, 8);
    let pixels: Vec<u16> = (0..100200 * 8)
        .map(|i| if i % 11 < 3 { 0 } else { 1 + (i % 7) as u16 })
        .collect();
    let mut actual = vec![1; 300000];
    let mut expected = actual.clone();
    let seed = || {
        let mut p = Palette::default();
        for i in 0..8 {
            p.mixed([i * 11, i * 7, i * 3], [0, i * 5, 0]);
        }
        p
    };
    let mut ap = seed();
    let mut ep = seed();
    let transform = GraphTransform {
        viewport,
        scale: 0.875,
        offset_x: -0.125,
        offset_y: 0.375,
    };
    project(
        &pixels,
        source,
        &mut actual,
        viewport,
        viewport,
        transform,
        metrics,
        1,
        &mut ap,
        [11, 17, 23],
        None,
    );
    project_frozen(
        &pixels,
        source,
        &mut expected,
        viewport,
        viewport,
        transform,
        metrics,
        1,
        &mut ep,
        [11, 17, 23],
    );
    assert_eq!(actual, expected);
    assert_eq!(ap.colors, ep.colors);
    assert_eq!(ap.glow, ep.glow);
}
