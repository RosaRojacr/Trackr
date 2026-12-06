//! Deterministic SIXEL colors scored after the terminal's integer decoding.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Definition {
    pub mode: u8,
    pub channels: [u16; 3],
    pub rgb: [u8; 3],
}

/// Foot truncates RGB percentages, unlike its rounded HLS conversion.
pub(super) fn rgb(percent: [u8; 3]) -> Definition {
    let channels = percent.map(|value| u16::from(value.min(100)));
    Definition {
        mode: 2,
        channels,
        rgb: channels.map(|value| (value * 255 / 100) as u8),
    }
}

fn hls(hue: u16, lum: u16, sat: u16) -> Definition {
    let hue = hue % 360;
    Definition {
        mode: 1,
        channels: [hue, lum, sat],
        rgb: decode_hls(hue, f64::from(lum) / 100.0, f64::from(sat) / 100.0),
    }
}

fn decode_hls(hue: u16, lightness: f64, saturation: f64) -> [u8; 3] {
    // SIXEL starts at blue.
    let conventional = (hue + 240) % 360;
    let chroma = (1.0 - (2.0 * lightness - 1.0).abs()) * saturation;
    let intermediate = chroma * (1.0 - (f64::from(conventional) / 60.0 % 2.0 - 1.0).abs());
    let offset = lightness - chroma / 2.0;
    let components = match conventional {
        0..=60 => [chroma, intermediate, 0.0],
        61..=120 => [intermediate, chroma, 0.0],
        121..=180 => [0.0, chroma, intermediate],
        181..=240 => [0.0, intermediate, chroma],
        241..=300 => [intermediate, 0.0, chroma],
        _ => [chroma, 0.0, intermediate],
    };
    components.map(|value| ((value + offset) * 255.0).round() as u8)
}

/// Some SIXEL decoders quantize S and L to eight bits before applying
/// the hue. Keep RGB if HLS could make an opaque panel worse on either
/// decoder. Only runs for distinct fills.
pub(super) fn panel_fill(color: [u8; 3]) -> Definition {
    let rgb_def = rgb(color.map(|c| ((u16::from(c) * 100 + 127) / 255) as u8));
    let low = *color.iter().min().unwrap();
    let high = *color.iter().max().unwrap();
    if low == high {
        return rgb_def;
    }
    let [r, g, b] = color.map(f64::from);
    let span = f64::from(high - low);
    let sector = if color[0] == high { (g - b) / span }
        else if color[1] == high { 2.0 + (b - r) / span }
        else { 4.0 + (r - g) / span };
    let sum = f64::from(high) + f64::from(low);
    let hue = (sector * 60.0 + 120.0).round().rem_euclid(360.0) as u16;
    let lum = (sum * 100.0 / 510.0).round() as u16;
    let sat = (span * 100.0 / (255.0 - (sum - 255.0).abs())).round() as u16;
    let hls_def = hls(hue, lum, sat);
    let byte_fraction = |percent: u16| f64::from(percent * 255 / 100) / 255.0;
    let quantized = decode_hls(hue, byte_fraction(lum), byte_fraction(sat));
    let distance = |decoded: [u8; 3]| -> i32 {
        (0..3).map(|i| (i32::from(color[i]) - i32::from(decoded[i])).pow(2)).sum()
    };
    if distance(hls_def.rgb).max(distance(quantized)) < distance(rgb_def.rgb) {
        hls_def
    } else {
        rgb_def
    }
}

const LUMINANCE: [f64; 3] = [0.2126, 0.7152, 0.0722];

fn error(decoded: [u8; 3], target: [f64; 3]) -> f64 {
    let dr = f64::from(decoded[0]) - target[0];
    let dg = f64::from(decoded[1]) - target[1];
    let db = f64::from(decoded[2]) - target[2];
    let channel = dr.abs().max(dg.abs()).max(db.abs());
    let luminance = dr * LUMINANCE[0] + dg * LUMINANCE[1] + db * LUMINANCE[2];
    channel.max(4.0 * luminance.abs())
}

fn consider(best: &mut Definition, best_error: &mut f64, target: [f64; 3], candidate: Definition) {
    let candidate_error = error(candidate.rgb, target);
    // RGB candidates run first, so an equal-quality HLS definition never replaces
    // their stable mode-2 representation. HLS ties retain traversal order too.
    if candidate_error < *best_error {
        *best = candidate;
        *best_error = candidate_error;
    }
}

/// Find nearby protocol colors without coordinates, dithering, or allocations.
///
/// The RGB incumbent bounds HLS lightness and saturation by decoded channel
/// error. At most six integer lightness values can survive that bound. For each
/// saturation, two channels are fixed within a hue sextant; the remaining one
/// has a convex channel/luminance error. Only the hues bracketing its two best
/// integer values need decoding. This also explores otherwise unstable hue
/// angles near neutral, without scanning a hue wheel or a full-gamut table.
pub(super) fn encode(target: [f32; 3]) -> Definition {
    let target = target.map(|value| f64::from(value.clamp(0.0, 255.0)));
    // Bracket the decoded integer, not the unrounded percentage: for example,
    // 8% decodes to 20, so a target of 20.3 must also consider 9%, not just 7%.
    let lower = target
        .map(|value| ((((value.floor() + 1.0) * 100.0 / 255.0).ceil() as u16 - 1).min(100)) as u8);
    let upper = target.map(|value| (value.ceil() * 100.0 / 255.0).ceil().min(100.0) as u8);
    let mut best = rgb(lower);
    let mut best_error = error(best.rgb, target);

    if target[0] == target[1] && target[1] == target[2] {
        // Luminance weighting must never turn authored gray into colored ink.
        consider(&mut best, &mut best_error, target, rgb([upper[0]; 3]));
        let percent = target[0] * (100.0 / 255.0);
        for lum in percent.floor() as u16..=percent.ceil() as u16 {
            consider(&mut best, &mut best_error, target, hls(0, lum, 0));
        }
        return best;
    }

    for red in lower[0]..=upper[0] {
        for green in lower[1]..=upper[1] {
            for blue in lower[2]..=upper[2] {
                consider(&mut best, &mut best_error, target, rgb([red, green, blue]));
            }
        }
    }
    if best_error == 0.0 {
        return best;
    }

    let minimum = target.into_iter().fold(f64::INFINITY, f64::min);
    let maximum = target.into_iter().fold(f64::NEG_INFINITY, f64::max);
    let midpoint = (minimum + maximum) / 2.0;
    // Half a decoded unit accounts for rounding; the tiny margin only keeps
    // floating-point bound arithmetic from discarding a boundary candidate.
    let radius = best_error + 0.500_000_001;
    let first_lum = ((midpoint - radius) * (100.0 / 255.0)).ceil().max(0.0) as u16;
    let last_lum = ((midpoint + radius) * (100.0 / 255.0)).floor().min(100.0) as u16;
    for lum in first_lum..=last_lum {
        let lightness = f64::from(lum) / 100.0;
        let chroma_scale = 1.0 - (2.0 * lightness - 1.0).abs();
        if chroma_scale == 0.0 {
            consider(&mut best, &mut best_error, target, hls(0, lum, 0));
            continue;
        }
        let center = lightness * 255.0;
        let half_span = chroma_scale * 255.0 / 2.0;
        let radius = best_error + 0.500_000_001;
        let first_sat = (((maximum - center - radius).max(center - minimum - radius) / half_span)
            * 100.0)
            .ceil()
            .max(0.0) as u16;
        let last_sat = (((maximum - center + radius).min(center - minimum + radius) / half_span)
            * 100.0)
            .floor()
            .min(100.0) as u16;
        for sat in first_sat..=last_sat {
            let chroma = chroma_scale * (f64::from(sat) / 100.0);
            let offset = lightness - chroma / 2.0;
            let low = (offset * 255.0).round() as u8;
            let high = ((chroma + offset) * 255.0).round() as u8;
            if low == high {
                consider(&mut best, &mut best_error, target, hls(0, lum, sat));
                continue;
            }
            // Conventional hue order: (maximum, varying, minimum) channels.
            for (sextant, (max, varying, min)) in [
                (0, 1, 2),
                (1, 0, 2),
                (1, 2, 0),
                (2, 1, 0),
                (2, 0, 1),
                (0, 2, 1),
            ]
            .into_iter()
            .enumerate()
            {
                let max_delta = f64::from(high) - target[max];
                let min_delta = f64::from(low) - target[min];
                if max_delta.abs().max(min_delta.abs()) > best_error {
                    continue;
                }
                let fixed_luminance = max_delta * LUMINANCE[max] + min_delta * LUMINANCE[min];
                let ideal = (target[varying]
                    - 4.0 * fixed_luminance / (1.0 + 4.0 * LUMINANCE[varying]))
                    .clamp(f64::from(low), f64::from(high));
                let angles = [ideal.floor(), ideal.ceil()].map(|value| {
                    let fraction = ((value / 255.0 - offset) / chroma).clamp(0.0, 1.0);
                    60.0 * (sextant as f64
                        + if sextant % 2 == 0 {
                            fraction
                        } else {
                            1.0 - fraction
                        })
                });
                let hues = [
                    angles[0].floor() as u16,
                    angles[0].ceil() as u16,
                    angles[1].floor() as u16,
                    angles[1].ceil() as u16,
                ];
                for (index, conventional) in hues.into_iter().enumerate() {
                    if hues[..index].contains(&conventional) {
                        continue;
                    }
                    consider(
                        &mut best,
                        &mut best_error,
                        target,
                        hls((conventional + 120) % 360, lum, sat),
                    );
                }
            }
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    // Independent hue-component formulation: do not use the encoder's chroma
    // sextants or its cached RGB when checking the emitted protocol definition.
    fn decode(definition: Definition) -> [u8; 3] {
        let [hue, lum, sat] = definition.channels;
        if definition.mode == 2 {
            return definition.channels.map(|value| (value * 255 / 100) as u8);
        }
        assert_eq!(definition.mode, 1);
        let hue = f64::from((hue + 240) % 360) / 360.0;
        let lum = f64::from(lum) / 100.0;
        let sat = f64::from(sat) / 100.0;
        let upper = if lum <= 0.5 {
            lum * (1.0 + sat)
        } else {
            lum + sat - lum * sat
        };
        let lower = 2.0 * lum - upper;
        [hue + 1.0 / 3.0, hue, hue - 1.0 / 3.0].map(|hue| {
            let hue = hue.rem_euclid(1.0);
            let value = if hue < 1.0 / 6.0 {
                lower + (upper - lower) * 6.0 * hue
            } else if hue < 0.5 {
                upper
            } else if hue < 2.0 / 3.0 {
                lower + (upper - lower) * (2.0 / 3.0 - hue) * 6.0
            } else {
                lower
            };
            (value * 255.0).round() as u8
        })
    }

    #[test]
    fn rgb_percentages_truncate_and_hls_uses_the_sixel_hue_wheel() {
        assert_eq!(decode(rgb([6, 7, 8])), [15, 17, 20]);
        assert_eq!(rgb([6, 7, 8]).rgb, [15, 17, 20]);
        for (hue, expected) in [
            (0, [0, 0, 255]),
            (60, [255, 0, 255]),
            (120, [255, 0, 0]),
            (180, [255, 255, 0]),
            (240, [0, 255, 0]),
            (300, [0, 255, 255]),
            (360, [0, 0, 255]),
            (359, [0, 4, 255]),
            (1, [4, 0, 255]),
        ] {
            let definition = hls(hue, 50, 100);
            assert_eq!(decode(definition), expected, "hue {hue}");
            assert_eq!(definition.rgb, expected, "hue {hue}");
        }
    }

    #[test]
    fn neutral_input_stays_neutral_and_representable_colors_stay_exact() {
        for level in 0..=1020 {
            let value = level as f32 / 4.0;
            let definition = encode([value; 3]);
            let decoded = decode(definition);
            assert_eq!(decoded, definition.rgb);
            assert_eq!(decoded[0], decoded[1]);
            assert_eq!(decoded[1], decoded[2]);
            assert!((f32::from(decoded[0]) - value).abs() <= 1.5);
        }
        for target in [[0, 0, 0], [255, 255, 255], [255, 0, 0], [15, 17, 20]] {
            let definition = encode(target.map(f32::from));
            assert_eq!(decode(definition), target);
        }
    }

    #[test]
    fn dark_fades_have_distinct_monotone_decoded_columns() {
        let from = [16.0, 16.0, 20.0];
        // The luma-weighted optimum can trade a little blue-channel precision
        // for smoother brightness in the more saturated selected ramp.
        for (to, channel_limit) in [([34.0, 33.0, 40.0], 1.5), ([98.0, 55.0, 133.0], 2.0)] {
            let mut previous = None;
            for column in 0..=32 {
                let target = std::array::from_fn(|channel| {
                    from[channel] + (to[channel] - from[channel]) * column as f32 / 32.0
                });
                let definition = encode(target);
                let decoded = decode(definition);
                assert_eq!(decoded, definition.rgb, "column {column}: {definition:?}");
                for channel in 0..3 {
                    assert!(
                        (f32::from(decoded[channel]) - target[channel]).abs() <= channel_limit,
                        "column {column}: {target:?} -> {definition:?}"
                    );
                }
                let luminance: f64 = (0..3)
                    .map(|channel| f64::from(decoded[channel]) * LUMINANCE[channel])
                    .sum();
                if let Some((previous_rgb, previous_luminance)) = previous {
                    assert_ne!(decoded, previous_rgb, "column {column}: {definition:?}");
                    assert!(
                        luminance > previous_luminance,
                        "column {column}: {definition:?}"
                    );
                }
                previous = Some((decoded, luminance));
            }
        }
    }
}
