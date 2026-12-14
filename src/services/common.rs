use std::io::Read;

use crate::error::Result;

/// Return `value`, or all of stdin when `value` is `-`.
pub fn stdin_or_bytes(value: &str) -> Result<Vec<u8>> {
    if value != "-" {
        return Ok(value.as_bytes().to_vec());
    }
    let mut bytes = Vec::new();
    std::io::stdin().read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// Return `value`, or stdin without a single trailing newline when `value` is `-`.
pub fn stdin_or_string(value: &str) -> Result<String> {
    if value != "-" {
        return Ok(value.to_owned());
    }
    let mut out = String::new();
    std::io::stdin().read_to_string(&mut out)?;
    Ok(strip_trailing_newline(&out).to_owned())
}

pub fn strip_trailing_newline(value: &str) -> &str {
    value
        .strip_suffix("\r\n")
        .or_else(|| value.strip_suffix('\n'))
        .or_else(|| value.strip_suffix('\r'))
        .unwrap_or(value)
}

#[cfg(test)]
mod tests {
    #[test]
    fn strip_trailing_newline_only_removes_one_terminator() {
        assert_eq!(super::strip_trailing_newline("hello\n"), "hello");
        assert_eq!(super::strip_trailing_newline("hello\r\n"), "hello");
        assert_eq!(super::strip_trailing_newline("hello\n\n"), "hello\n");
        assert_eq!(super::strip_trailing_newline("hello"), "hello");
    }
}
