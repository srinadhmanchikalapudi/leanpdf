use std::cmp::Ordering;

/// Case-insensitive "natural" order: file2 sorts before file10.
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (mut ai, mut bi) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (ai.peek().copied(), bi.peek().copied()) {
            (None, None) => return Ordering::Equal,
            (None, _) => return Ordering::Less,
            (_, None) => return Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let mut na = String::new();
                let mut nb = String::new();
                while let Some(&c) = ai.peek() {
                    if c.is_ascii_digit() {
                        na.push(c);
                        ai.next();
                    } else {
                        break;
                    }
                }
                while let Some(&c) = bi.peek() {
                    if c.is_ascii_digit() {
                        nb.push(c);
                        bi.next();
                    } else {
                        break;
                    }
                }
                let (ta, tb) = (na.trim_start_matches('0'), nb.trim_start_matches('0'));
                let o = ta.len().cmp(&tb.len()).then_with(|| ta.cmp(tb));
                if o != Ordering::Equal {
                    return o;
                }
            }
            (Some(x), Some(y)) => {
                let o = x.to_lowercase().cmp(y.to_lowercase());
                if o != Ordering::Equal {
                    return o;
                }
                ai.next();
                bi.next();
            }
        }
    }
}

pub fn base_name(rel: &str) -> &str {
    rel.rsplit(['/', '\\']).next().unwrap_or(rel)
}

pub fn dir_name(rel: &str) -> &str {
    match rel.rfind('/') {
        Some(i) => &rel[..i],
        None => "",
    }
}

/// "D:20260301103000-05'00'" -> "2026-03-01"
pub fn pdf_date(raw: &str) -> String {
    let digits: String = raw.trim_start_matches("D:").chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.len() >= 8 {
        format!("{}-{}-{}", &digits[0..4], &digits[4..6], &digits[6..8])
    } else {
        raw.to_string()
    }
}

/// Words typed in the search box that should be highlighted inside the PDF.
pub fn terms_from_query(q: &str) -> Vec<String> {
    let t = q.trim();
    if t.len() >= 2 && t.starts_with('"') && t.ends_with('"') {
        return vec![t[1..t.len() - 1].trim().to_string()];
    }
    t.split(|c: char| !c.is_alphanumeric()).filter(|w| w.chars().count() >= 2).map(str::to_string).collect()
}

/// Whether an address found in a PDF may be opened: web and mail addresses only, so a
/// document cannot start a program or open a local file.
pub fn safe_link(url: &str) -> bool {
    let l = url.to_ascii_lowercase();
    url.len() <= 2000 && !url.chars().any(char::is_control) && ["https://", "http://", "mailto:"].iter().any(|p| l.starts_with(p))
}

/// Opens a web or mail address with the program Windows has for it. The address is handed to
/// Windows as it is, never through a command line, so nothing in it can run a command.
pub fn open_url(url: &str) {
    if !safe_link(url) {
        return;
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::Shell::ShellExecuteW;
        use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
        let wide = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
        let (verb, target) = (wide("open"), wide(url));
        unsafe {
            ShellExecuteW(std::ptr::null_mut(), verb.as_ptr(), target.as_ptr(), std::ptr::null(), std::ptr::null(), SW_SHOWNORMAL);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn natural_order_puts_2_before_10() {
        let mut v = vec!["gamma-10.pdf", "gamma-2.pdf", "Gamma-1.pdf"];
        v.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(v, ["Gamma-1.pdf", "gamma-2.pdf", "gamma-10.pdf"]);
    }

    #[test]
    fn only_web_and_mail_addresses_may_be_opened() {
        for ok in ["https://example.com/a?b=1&c=2", "HTTP://example.com", "mailto:someone@example.com"] {
            assert!(safe_link(ok), "{ok}");
        }
        for bad in ["file:///C:/Windows/System32/calc.exe", "javascript:alert(1)", "C:\\Windows\\notepad.exe", "example.com", "https://a\nb"] {
            assert!(!safe_link(bad), "{bad}");
        }
    }

    #[test]
    fn names_and_dirs() {
        assert_eq!(base_name("a/b/c.pdf"), "c.pdf");
        assert_eq!(dir_name("a/b/c.pdf"), "a/b");
        assert_eq!(dir_name("c.pdf"), "");
    }

    #[test]
    fn pdf_dates() {
        assert_eq!(pdf_date("D:20260301103000-05'00'"), "2026-03-01");
        assert_eq!(pdf_date("garbage"), "garbage");
    }

    #[test]
    fn search_terms() {
        assert_eq!(terms_from_query("contract renewal"), ["contract", "renewal"]);
        assert_eq!(terms_from_query("\"payment terms\""), ["payment terms"]);
        assert!(terms_from_query("a").is_empty());
    }
}
