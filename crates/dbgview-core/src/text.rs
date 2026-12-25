//! Decoding of narrow debug strings.
//!
//! `OutputDebugStringW` converts to the *sender's* ANSI code page before the text
//! reaches the DBWIN buffer; processes with a UTF-8 active code page (manifest) send
//! UTF-8. Strict UTF-8 is tried first (ASCII is valid UTF-8), the system ACP second.

use windows_sys::Win32::Globalization::{CP_ACP, MultiByteToWideChar};

pub fn decode_into(bytes: &[u8], out: &mut String, scratch: &mut Vec<u16>) {
    match std::str::from_utf8(bytes) {
        Ok(s) => out.push_str(s),
        Err(_) => decode_acp(bytes, out, scratch),
    }
}

/// Length of an unfinished character at the end of otherwise valid UTF-8.
pub fn unfinished_utf8(bytes: &[u8]) -> usize {
    match std::str::from_utf8(bytes) {
        Err(e) if e.error_len().is_none() => bytes.len() - e.valid_up_to(),
        _ => 0,
    }
}

fn decode_acp(bytes: &[u8], out: &mut String, scratch: &mut Vec<u16>) {
    let len = bytes.len() as i32;
    let n = unsafe { MultiByteToWideChar(CP_ACP, 0, bytes.as_ptr(), len, std::ptr::null_mut(), 0) };
    if n <= 0 {
        out.push_str(&String::from_utf8_lossy(bytes));
        return;
    }
    scratch.clear();
    scratch.resize(n as usize, 0);
    let n = unsafe { MultiByteToWideChar(CP_ACP, 0, bytes.as_ptr(), len, scratch.as_mut_ptr(), n) };
    out.extend(
        char::decode_utf16(scratch[..n.max(0) as usize].iter().copied())
            .map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER)),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf8_passes_through() {
        let mut s = String::new();
        decode_into("привет 🦀".as_bytes(), &mut s, &mut Vec::new());
        assert_eq!(s, "привет 🦀");
    }

    #[test]
    fn invalid_utf8_falls_back_without_loss_of_ascii() {
        let mut s = String::new();
        // 0xE9 is 'é' in cp1252 and 'й' in cp1251; never valid UTF-8 on its own.
        decode_into(b"abc \xE9 def", &mut s, &mut Vec::new());
        assert!(s.starts_with("abc ") && s.ends_with(" def"), "{s:?}");
        assert_eq!(s.chars().count(), 9);
    }
}
