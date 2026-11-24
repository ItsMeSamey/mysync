#![forbid(unsafe_code)]

use crate::backend::VideoFormat;

const MAX_ACCESS_UNIT_BYTES: usize = 8 * 1024 * 1024;
const MAX_PARAMETER_SET_BYTES: usize = 4096;
const MAX_NALS: usize = 4096;
const MAX_RAW_FRAME_BYTES: u64 = 36 * 1024 * 1024;

/// Fit to 1920x1080 (or its portrait equivalent) without upscaling. Each axis
/// rounds inward to an even pixel count; arbitrary window ratios can therefore
/// differ by less than two output pixels from the ideal aspect-preserving fit.
pub fn fit_output_dimensions(width: u32, height: u32) -> Result<(u32, u32), String> {
    let raw_bytes = u64::from(width)
        .checked_mul(u64::from(height))
        .and_then(|pixels| pixels.checked_mul(4));
    if width < 2
        || height < 2
        || width.max(height) > 4096
        || width.min(height) > 2160
        || raw_bytes.is_none_or(|bytes| bytes > MAX_RAW_FRAME_BYTES)
    {
        return Err("The selected source has unsupported dimensions".into());
    }
    let (max_width, max_height) = if width >= height {
        (1920_u64, 1080_u64)
    } else {
        (1080_u64, 1920_u64)
    };
    let (width, height) = (u64::from(width), u64::from(height));
    let (scaled_width, scaled_height) = if width <= max_width && height <= max_height {
        (width, height)
    } else if width * max_height >= height * max_width {
        (max_width, height * max_width / width)
    } else {
        (width * max_height / height, max_height)
    };
    let output = ((scaled_width & !1) as u32, (scaled_height & !1) as u32);
    if output.0 < 2 || output.1 < 2 {
        return Err("The selected source is too narrow for the desktop video format".into());
    }
    Ok(output)
}

/// Extract signaling metadata from a complete first access unit produced by
/// our encoder. This reads Annex-B framing, not the SPS/slice syntax: dimensions
/// must be the same output dimensions supplied to that encoder.
pub fn format_from_first_access_unit(
    width: u32,
    height: u32,
    fps: u32,
    bytes: &[u8],
) -> Result<(VideoFormat, u32), String> {
    if bytes.is_empty() || bytes.len() > MAX_ACCESS_UNIT_BYTES {
        return Err("The initial desktop frame exceeds its format limit".into());
    }
    let (mut offset, mut prefix_len) =
        start_code(bytes, 0).ok_or("The encoder did not produce Annex-B video")?;
    if bytes[..offset].iter().any(|byte| *byte != 0) {
        return Err("The initial desktop frame has data before its first NAL unit".into());
    }

    let mut sps: Option<Vec<u8>> = None;
    let mut pps: Option<Vec<u8>> = None;
    let mut has_idr = false;
    let mut count = 0;
    loop {
        count += 1;
        if count > MAX_NALS {
            return Err("The initial desktop frame has too many NAL units".into());
        }
        let payload_start = offset + prefix_len;
        let next = start_code(bytes, payload_start);
        let mut payload_end = next.map_or(bytes.len(), |(position, _)| position);
        // Annex-B permits trailing_zero_8bits outside the NAL payload.
        while payload_end > payload_start && bytes[payload_end - 1] == 0 {
            payload_end -= 1;
        }
        let nal = &bytes[payload_start..payload_end];
        if nal.is_empty() || nal[0] & 0x80 != 0 {
            return Err("The encoder produced an empty or invalid NAL unit".into());
        }
        match nal[0] & 0x1f {
            7 => store_parameter_set(&mut sps, nal, 5, "SPS")?,
            8 => store_parameter_set(&mut pps, nal, 2, "PPS")?,
            5 if nal.len() > 1 => {
                if sps.is_none() || pps.is_none() {
                    return Err("The first desktop keyframe precedes its parameter sets".into());
                }
                has_idr = true;
            }
            5 => return Err("The first desktop keyframe is truncated".into()),
            0 | 24..=31 => {
                return Err("The encoder produced an unsupported Annex-B NAL unit".into());
            }
            _ => {}
        }
        match next {
            Some((next_offset, next_prefix)) => {
                offset = next_offset;
                prefix_len = next_prefix;
            }
            None => break,
        }
    }
    if !has_idr {
        return Err("The first desktop frame is not an IDR keyframe".into());
    }
    let sps = sps.ok_or("The first desktop frame has no SPS")?;
    let pps = pps.ok_or("The first desktop frame has no PPS")?;
    // RFC 6184 section 8.1: the three SPS bytes after its NAL header carry
    // profile_idc, profile-iop, and level_idc. Preserve all constraint bits.
    let profile_level_id = u32::from(sps[5]) << 16 | u32::from(sps[6]) << 8 | u32::from(sps[7]);
    if profile_level_id == 0 {
        return Err("The encoder produced an empty H.264 profile".into());
    }
    let format = VideoFormat {
        width,
        height,
        fps,
        sps_annex_b: sps,
        pps_annex_b: pps,
    };
    format.validate()?;
    Ok((format, profile_level_id))
}

/// Keep bitrate adaptation inside the initially negotiated decoder envelope.
/// RFC 6184 section 8.1 encodes Baseline/Main/Extended level 1b using bit 4
/// of profile-iop; every other profile constraint must remain unchanged here.
pub(crate) fn profile_fits_negotiation(negotiated: u32, actual: u32) -> bool {
    fn parts(value: u32) -> Option<(u32, u32)> {
        let profile = value >> 16;
        let level = value & 0xff;
        if !matches!(profile, 66 | 77 | 88)
            || !matches!(
                level,
                10 | 11
                    | 12
                    | 13
                    | 20
                    | 21
                    | 22
                    | 30
                    | 31
                    | 32
                    | 40
                    | 41
                    | 42
                    | 50
                    | 51
                    | 52
                    | 60
                    | 61
                    | 62
            )
        {
            return None;
        }
        let level_1b = level == 11 && value & 0x1000 != 0;
        let profile_mask = if level_1b { 0xffef00 } else { 0xffff00 };
        Some((value & profile_mask, if level_1b { 21 } else { level * 2 }))
    }
    match (parts(negotiated), parts(actual)) {
        (Some((expected_profile, ceiling)), Some((actual_profile, level))) => {
            expected_profile == actual_profile && level <= ceiling
        }
        _ => false,
    }
}

fn start_code(bytes: &[u8], from: usize) -> Option<(usize, usize)> {
    let mut position = from;
    while position.checked_add(3)? <= bytes.len() {
        if bytes[position..].starts_with(&[0, 0, 0, 1]) {
            return Some((position, 4));
        }
        if bytes[position..].starts_with(&[0, 0, 1]) {
            return Some((position, 3));
        }
        position += 1;
    }
    None
}

fn store_parameter_set(
    slot: &mut Option<Vec<u8>>,
    nal: &[u8],
    minimum: usize,
    label: &str,
) -> Result<(), String> {
    if nal.len() < minimum || nal.len() > MAX_PARAMETER_SET_BYTES - 4 {
        return Err(format!(
            "The initial desktop {label} is truncated or too large"
        ));
    }
    if nal[0] & 0x60 == 0 {
        return Err(format!(
            "The initial desktop {label} has no reference priority"
        ));
    }
    let mut annex_b = Vec::with_capacity(nal.len() + 4);
    annex_b.extend_from_slice(&[0, 0, 0, 1]);
    annex_b.extend_from_slice(nal);
    match slot {
        Some(previous) if *previous != annex_b => {
            Err(format!("The initial desktop frame changes its {label}"))
        }
        Some(_) => Ok(()),
        None => {
            *slot = Some(annex_b);
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn access_unit(prefix: &[u8]) -> Vec<u8> {
        let mut bytes = Vec::new();
        for nal in [
            &[0x67, 0x42, 0xe0, 0x28, 0x80][..],
            &[0x68, 0x80],
            &[0x65, 0x80],
        ] {
            bytes.extend_from_slice(prefix);
            bytes.extend_from_slice(nal);
        }
        bytes
    }

    #[test]
    fn adapted_profiles_keep_the_original_subprofile_and_level_ceiling() {
        for (negotiated, actual, allowed) in [
            (0x42c01f, 0x42c01f, true),
            (0x42c01f, 0x42c00a, true),
            (0x42c01f, 0x42d00b, true),
            (0x42c00b, 0x42d00b, true),
            (0x42d00b, 0x42c00a, true),
            (0x42d00b, 0x42c00b, false),
            (0x42c00a, 0x42d00b, false),
            (0x42c01f, 0x42c020, false),
            (0x42c01f, 0x42801e, false),
            (0x42c01f, 0x42d01e, false),
            (0x42c01f, 0x4dc01e, false),
            (0x42c01f, 0x42c000, false),
            (0x42c01f, 0x42c00e, false),
            (0, 0, false),
        ] {
            assert_eq!(
                profile_fits_negotiation(negotiated, actual),
                allowed,
                "{negotiated:06x} -> {actual:06x}"
            );
        }
    }

    #[test]
    fn takes_actual_profile_and_parameter_sets_from_both_start_code_forms() {
        for prefix in [&[0, 0, 1][..], &[0, 0, 0, 1]] {
            let bytes = access_unit(prefix);
            let (format, profile) = format_from_first_access_unit(1920, 1080, 60, &bytes).unwrap();
            assert_eq!(profile, 0x42e028);
            assert_eq!(
                format.sps_annex_b,
                [0, 0, 0, 1, 0x67, 0x42, 0xe0, 0x28, 0x80]
            );
            assert_eq!(format.pps_annex_b, [0, 0, 0, 1, 0x68, 0x80]);
            assert_eq!((format.width, format.height, format.fps), (1920, 1080, 60));
        }
    }

    #[test]
    fn allows_annex_b_leading_and_trailing_zero_bytes() {
        let mut bytes = vec![0, 0];
        bytes.extend(access_unit(&[0, 0, 1]));
        bytes.extend([0, 0, 0]);
        assert!(format_from_first_access_unit(640, 480, 30, &bytes).is_ok());
    }

    #[test]
    fn requires_parameter_sets_before_a_complete_idr() {
        let valid = access_unit(&[0, 0, 1]);
        let mut delta = valid.clone();
        let idr = delta.len() - 2;
        delta[idr] = 0x61;
        assert!(format_from_first_access_unit(640, 480, 30, &delta).is_err());
        let mut misplaced_idr = vec![0, 0, 1, 0x65, 0x80];
        misplaced_idr.extend(&valid);
        assert!(
            format_from_first_access_unit(640, 480, 30, &misplaced_idr)
                .unwrap_err()
                .contains("precedes its parameter sets")
        );
        let mut truncated = valid;
        truncated.pop();
        assert!(format_from_first_access_unit(640, 480, 30, &truncated).is_err());
    }

    #[test]
    fn rejects_truncated_and_oversized_parameter_sets() {
        let truncated_sps = [
            0, 0, 1, 0x67, 0x42, 0xe0, 0x28, 0, 0, 1, 0x68, 0x80, 0, 0, 1, 0x65, 0x80,
        ];
        assert!(
            format_from_first_access_unit(640, 480, 30, &truncated_sps)
                .unwrap_err()
                .contains("SPS is truncated")
        );
        let mut oversized_sps = vec![0, 0, 1, 0x67];
        oversized_sps.resize(4097, 0x80);
        oversized_sps.extend([0, 0, 1, 0x68, 0x80, 0, 0, 1, 0x65, 0x80]);
        assert!(format_from_first_access_unit(640, 480, 30, &oversized_sps).is_err());
    }

    #[test]
    fn rejects_changed_parameter_sets_or_data_before_first_nal() {
        let mut changed = access_unit(&[0, 0, 1]);
        changed.extend([0, 0, 1, 0x67, 0x42, 0xe0, 0x1f, 0x80]);
        assert!(format_from_first_access_unit(640, 480, 30, &changed).is_err());
        let mut junk = vec![0x80];
        junk.extend(access_unit(&[0, 0, 1]));
        assert!(format_from_first_access_unit(640, 480, 30, &junk).is_err());
    }

    #[test]
    fn accepts_portrait_format_and_rejects_invalid_output_metadata() {
        let bytes = access_unit(&[0, 0, 1]);
        assert!(format_from_first_access_unit(1080, 1920, 60, &bytes).is_ok());
        for (width, height, fps) in [(0, 480, 30), (641, 480, 30), (640, 480, 0), (640, 480, 61)] {
            assert!(format_from_first_access_unit(width, height, fps, &bytes).is_err());
        }
    }

    #[test]
    fn fits_landscape_portrait_square_and_odd_sources_without_upscaling() {
        assert_eq!(fit_output_dimensions(3840, 2160).unwrap(), (1920, 1080));
        assert_eq!(fit_output_dimensions(2160, 3840).unwrap(), (1080, 1920));
        assert_eq!(fit_output_dimensions(4096, 2160).unwrap(), (1920, 1012));
        assert_eq!(fit_output_dimensions(2160, 4096).unwrap(), (1012, 1920));
        assert_eq!(fit_output_dimensions(2160, 2160).unwrap(), (1080, 1080));
        assert_eq!(fit_output_dimensions(640, 480).unwrap(), (640, 480));
        assert_eq!(fit_output_dimensions(1919, 1079).unwrap(), (1918, 1078));
        assert_eq!(fit_output_dimensions(2560, 1440).unwrap(), (1920, 1080));
    }

    #[test]
    fn rejects_unsupported_or_unrepresentably_narrow_sources() {
        for (width, height) in [
            (0, 0),
            (1, 1080),
            (4097, 2160),
            (2161, 2161),
            (2, 4096),
            (u32::MAX, u32::MAX),
        ] {
            assert!(fit_output_dimensions(width, height).is_err());
        }
    }
}
