//! What is selected, kept in the URL fragment: `#/<folder>/<session>`.

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Route {
    pub folder: Option<String>,
    pub session: Option<String>,
}

impl Route {
    pub fn parse(fragment: &str) -> Self {
        let path = fragment.trim_start_matches('#').trim_start_matches('/');
        let mut parts = path
            .split('/')
            .map(decode)
            .map(|part| Some(part).filter(|p| !p.is_empty()));
        let folder = parts.next().flatten();
        let session = parts.next().flatten().filter(|_| folder.is_some());
        Self { folder, session }
    }

    pub fn fragment(&self) -> String {
        let mut out = String::from("#/");
        if let Some(folder) = &self.folder {
            out += &encode(folder);
            if let Some(session) = &self.session {
                out.push('/');
                out += &encode(session);
            }
        }
        out
    }
}

/// The token in a `#token=...` sign-in link.
pub fn token_from(fragment: &str) -> Option<String> {
    let token = fragment.strip_prefix("#token=")?;
    let token = decode(token.split('&').next().unwrap_or(""));
    Some(token.trim().to_owned()).filter(|t| !t.is_empty())
}

/// Percent-encodes one path or query component.
pub fn encode(s: &str) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(b as char);
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

fn decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |at: usize| bytes.get(at).and_then(|b| (*b as char).to_digit(16));
        if bytes[i] == b'%'
            && let (Some(high), Some(low)) = (hex(i + 1), hex(i + 2))
        {
            out.push((high * 16 + low) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        for (folder, session) in [
            ("agave", Some("1-2")),
            ("a b/c#d%", None),
            ("caf\u{e9}", Some("x")),
        ] {
            let route = Route {
                folder: Some(folder.into()),
                session: session.map(Into::into),
            };
            assert_eq!(Route::parse(&route.fragment()), route);
        }
        assert_eq!(Route::parse(&Route::default().fragment()), Route::default());
    }

    #[test]
    fn odd_fragments() {
        assert_eq!(Route::parse(""), Route::default());
        assert_eq!(
            Route::parse("#//x"),
            Route {
                folder: Some("x".into()),
                session: None
            }
        );
        assert_eq!(Route::parse("#/a%2").folder.as_deref(), Some("a%2"));
    }

    #[test]
    fn tokens() {
        assert_eq!(token_from("#token=abc%2D1").as_deref(), Some("abc-1"));
        assert_eq!(token_from("#token=abc&x=1").as_deref(), Some("abc"));
        assert_eq!(token_from("#token="), None);
        assert_eq!(token_from("#/token=abc"), None);
    }
}
