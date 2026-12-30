//! Opens a web link with the system browser. Any other kind of target is
//! refused: links come from documents and must not start programs.
use std::io::{Error, ErrorKind, Result};

fn is_web_link(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    (lower.starts_with("https://") || lower.starts_with("http://"))
        && !url.chars().any(|c| c.is_control() || c.is_whitespace() || c == '"')
}

pub fn open(url: &str) -> Result<()> {
    if !is_web_link(url) {
        return Err(Error::new(ErrorKind::InvalidInput, "not a web link"));
    }
    system_open(url)
}

#[cfg(windows)]
fn system_open(url: &str) -> Result<()> {
    use windows_sys::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL};
    let wide = |text: &str| text.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let (verb, target) = (wide("open"), wide(url));
    // SAFETY: both strings are NUL-terminated and outlive the call; the other
    // pointers may be null.
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            target.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    // Values up to 32 are error codes.
    if result as usize > 32 {
        Ok(())
    } else {
        Err(Error::other("the system could not open the link"))
    }
}

#[cfg(not(windows))]
fn system_open(url: &str) -> Result<()> {
    let program = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    std::process::Command::new(program).arg(url).spawn()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_web_links_reach_the_system() {
        assert!(super::is_web_link("https://example.org/a?b=1"));
        for url in ["file:///c:/a.exe", "calc.exe", "javascript:x", "http://a b", ""] {
            assert!(!super::is_web_link(url), "{url}");
            assert!(super::open(url).is_err());
        }
    }
}
