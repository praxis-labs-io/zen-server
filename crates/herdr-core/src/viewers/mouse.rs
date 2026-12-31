// Modified by Praxis Labs.
//! Mouse reports in viewer input: which count as a person typing.

/// Moving the pointer is not typing: only mouse reports, each with the motion bit.
pub(super) fn mouse_motion_only(bytes: &[u8]) -> bool {
    mouse_reports_only(bytes, |button| button & 32 != 0)
}

/// Whether `bytes` are only mouse reports, each with a button code `counts` accepts.
pub(super) fn mouse_reports_only(mut bytes: &[u8], counts: impl Fn(u32) -> bool) -> bool {
    while let Some((button, rest)) = mouse_report(bytes) {
        if !counts(button) {
            return false;
        }
        if rest.is_empty() {
            return true;
        }
        bytes = rest;
    }
    false
}

/// A mouse report's button code and the bytes after it, in SGR (`ESC [ < b ; x ; y M`),
/// urxvt (`ESC [ b ; x ; y M`), X10 or UTF-8 (`ESC [ M b x y`) form.
/// None when it is not one, or is cut off.
pub(crate) fn mouse_report(bytes: &[u8]) -> Option<(u32, &[u8])> {
    let rest = bytes.strip_prefix(b"\x1b[")?;
    if let Some(mut rest) = rest.strip_prefix(b"M") {
        let mut codes = [0; 3];
        for code in &mut codes {
            (*code, rest) = match rest {
                [a @ 0xc2..=0xdf, b @ 0x80..=0xbf, rest @ ..] => (u32::from(a & 0x1f) << 6 | u32::from(b & 0x3f), rest),
                [0xc2..=0xdf] | [] => return None,
                [a, rest @ ..] => (u32::from(*a), rest),
            };
        }
        return Some((codes[0].saturating_sub(32), rest));
    }
    let (sgr, rest) = rest.strip_prefix(b"<").map_or((false, rest), |rest| (true, rest));
    let end = rest.iter().position(|b| !b.is_ascii_digit() && *b != b';')?;
    let fields: Vec<u32> =
        rest[..end].split(|b| *b == b';').map(|f| std::str::from_utf8(f).ok()?.parse().ok()).collect::<Option<_>>()?;
    let button = match (rest[end], sgr) {
        (b'M' | b'm', true) => fields[0],
        (b'M', false) => fields[0].saturating_sub(32),
        _ => return None,
    };
    (fields.len() == 3).then_some((button, &rest[end + 1..]))
}
