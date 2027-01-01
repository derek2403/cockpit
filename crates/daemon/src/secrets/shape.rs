//! What a name says about its value, and whether a value looks like one that was made at random.
//! Both err, so a finding needs the two to agree, or a form that only keys have.

/// What the name of a variable, a field or a function says about the value beside it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Name {
    /// Such as `API_KEY` or `dbPassword`.
    Secret,
    /// Meant to be seen, such as `PUBLIC_KEY`, `TOKEN_ADDRESS` or `PACKAGE_ID`.
    Open,
    Plain,
}

const SECRET_WORDS: [&str; 31] = [
    "secret",
    "secrets",
    "token",
    "tokens",
    "password",
    "passwd",
    "passphrase",
    "pwd",
    "key",
    "keys",
    "apikey",
    "privkey",
    "secretkey",
    "private",
    "priv",
    "mnemonic",
    "seed",
    "credential",
    "credentials",
    "auth",
    "authorization",
    "bearer",
    "signer",
    "keypair",
    "deployer",
    "salt",
    "jwt",
    "dsn",
    "pk",
    "sk",
    "webhook",
];
/// As the last word they say what the value is, whatever stands before: `KEY_ID`, `TOKEN_URL`.
const OPEN_ENDS: [&str; 40] = [
    "id",
    "ids",
    "address",
    "addr",
    "url",
    "uri",
    "domain",
    "host",
    "path",
    "file",
    "dir",
    "name",
    "symbol",
    "decimals",
    "mint",
    "expiry",
    "expires",
    "ttl",
    "type",
    "kind",
    "length",
    "len",
    "size",
    "prefix",
    "header",
    "endpoint",
    "issuer",
    "audience",
    "algorithm",
    "alg",
    "version",
    "enabled",
    "count",
    "program",
    "contract",
    "account",
    "hash",
    "digest",
    "label",
    "field",
];
/// These name a thing with an address as often as a secret: a coin is a token as well.
const ADDRESSED_WORDS: [&str; 7] = [
    "token", "tokens", "signer", "deployer", "auth", "salt", "webhook",
];
const OPEN_WORDS: [&str; 14] = [
    "public",
    "pub",
    "pubkey",
    "anon",
    "vite",
    "gatsby",
    "example",
    "sample",
    "fake",
    "mock",
    "dummy",
    "test",
    "placeholder",
    "checksum",
];

/// The words of a name in lower case: `apiKey`, `API_KEY` and `api-key` are `api`, `key`.
pub fn words(name: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut before: Option<char> = None;
    let mut chars = name.chars().peekable();
    while let Some(c) = chars.next() {
        if !c.is_ascii_alphanumeric() {
            words.push(std::mem::take(&mut word));
            before = None;
            continue;
        }
        // `fooBar` and `HTTPServer` both begin a word at a capital that a small letter is next to.
        let begins = c.is_ascii_uppercase()
            && before.is_some_and(|b| {
                b.is_ascii_lowercase()
                    || b.is_ascii_digit()
                    || chars.peek().is_some_and(char::is_ascii_lowercase)
            });
        if begins {
            words.push(std::mem::take(&mut word));
        }
        word.push(c.to_ascii_lowercase());
        before = Some(c);
    }
    words.push(word);
    words.retain(|word| !word.is_empty());
    words
}

pub fn name(name: &str) -> Name {
    let words = words(name);
    let has = |list: &[&str]| words.iter().any(|word| list.contains(&word.as_str()));
    let ends_open = words
        .last()
        .is_some_and(|last| OPEN_ENDS.contains(&last.as_str()));
    // `REACT_APP_` is two words.
    let for_pages = words.len() > 2 && words[0] == "react" && words[1] == "app";
    if ends_open || for_pages || has(&OPEN_WORDS) {
        Name::Open
    } else if has(&SECRET_WORDS) {
        Name::Secret
    } else {
        Name::Plain
    }
}

/// Whether it is surely a name, and not a piece of a key that has a word such as `sk` in it by
/// chance. Names are shown and values never, so it errs on the side of a value.
pub fn can_be_shown(name: &str) -> bool {
    let words = words(name);
    let digits = name.bytes().filter(u8::is_ascii_digit).count();
    // The letters of a key change between small and capital all the time.
    let is_mixed = words.len() >= 4 && name.len() < words.len() * 3;
    name.len() <= 64 && digits <= 4 && !is_mixed
}

/// Whether the name speaks of a key or a password, and not only of a token or a signer, which on
/// a blockchain have addresses that look like keys.
pub fn names_key(name: &str) -> bool {
    let is_key = |word: &String| {
        SECRET_WORDS.contains(&word.as_str()) && !ADDRESSED_WORDS.contains(&word.as_str())
    };
    words(name).iter().any(is_key)
}

/// An address of Ethereum, Sui or Solana, or something of the same form.
pub fn is_address(value: &str) -> bool {
    match value.strip_prefix("0x") {
        Some(hex) => is_hex(hex) && [40, 64].contains(&hex.len()),
        None => (43..=44).contains(&value.len()) && value.bytes().all(is_base58),
    }
}

/// Stands in for a value, in a template or an example.
pub fn is_placeholder(value: &str) -> bool {
    const MARKS: [&str; 24] = [
        "example",
        "sample",
        "placeholder",
        "changeme",
        "change-me",
        "change_me",
        "your",
        "dummy",
        "fake",
        "mock",
        "test",
        "demo",
        "todo",
        "replace",
        "redacted",
        "insert",
        "xxxx",
        "....",
        "****",
        "0000000",
        "1234567",
        "abcdefg",
        "process.env",
        "secrets.",
    ];
    let lower = value.to_ascii_lowercase();
    let mut distinct: Vec<u8> = lower.bytes().collect();
    distinct.sort_unstable();
    distinct.dedup();
    distinct.len() < 5
        || MARKS.iter().any(|mark| lower.contains(mark))
        // Filled in by a program: `${TOKEN}`, `$TOKEN`, `<token>`, `{{ token }}`, `%s`.
        || value.contains(['$', '<', '>', '{', '}', '%', '(', ')', ' '])
}

pub fn is_hex(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|b| b.is_ascii_hexdigit())
}

/// As bitcoin and Solana write keys and addresses.
pub fn is_base58(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() && !b"0OIl".contains(&byte)
}

fn is_uuid(value: &str) -> bool {
    let parts: Vec<&str> = value.split('-').collect();
    parts.len() == 5
        && parts.iter().map(|part| part.len()).eq([8, 4, 4, 4, 12])
        && parts.iter().all(|part| is_hex(part))
}

/// Bits per character, as if each were drawn by the share it has in the value.
fn entropy(value: &str) -> f64 {
    let mut counts = [0_u32; 256];
    for byte in value.bytes() {
        counts[usize::from(byte)] += 1;
    }
    let total = value.len() as f64;
    let bits = |count: &u32| {
        let share = f64::from(*count) / total;
        -share * share.log2()
    };
    counts.iter().filter(|count| **count > 0).map(bits).sum()
}

/// Whether it reads like the work of a random generator rather than of a person: long, of
/// letters and digits well mixed, and not a name, a path, an address or a version.
pub fn looks_random(value: &str) -> bool {
    let hex = value.strip_prefix("0x").unwrap_or(value);
    if hex.len() >= 32 && is_hex(hex) {
        return entropy(hex) >= 3.0 && !is_placeholder(hex);
    }
    if !(20..=512).contains(&value.len())
        || !value.bytes().all(|b| b.is_ascii_graphic())
        || is_placeholder(value)
        || is_uuid(value)
    {
        return false;
    }
    let count = |is: fn(&u8) -> bool| value.bytes().filter(is).count();
    let letters = count(u8::is_ascii_alphabetic);
    let others = value.len() - count(u8::is_ascii_alphanumeric);
    // Digits here and there, and not only a number at the end of a name.
    let runs_of_digits = value
        .as_bytes()
        .chunk_by(|a, b| a.is_ascii_digit() == b.is_ascii_digit())
        .filter(|run| run[0].is_ascii_digit())
        .count();
    letters >= 6
        && runs_of_digits >= 2
        && others <= (value.len() / 8).max(2)
        && entropy(value) >= 3.5
}

/// Such as `localhost:3000`.
fn is_port(value: &str) -> bool {
    let port = value.rsplit_once(':').map(|(_, port)| port);
    port.is_some_and(|port| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()))
}

/// A password that somebody has chosen: too short or too plain for [`looks_random`], but
/// neither a word nor a number.
pub fn looks_chosen(value: &str) -> bool {
    let count = |is: fn(&u8) -> bool| value.bytes().filter(is).count();
    (8..=512).contains(&value.len())
        && value.bytes().all(|b| b.is_ascii_graphic())
        && !is_placeholder(value)
        && count(u8::is_ascii_alphabetic) >= 2
        && count(u8::is_ascii_alphabetic) < value.len()
        && count(u8::is_ascii_digit) >= 1
        && !value.contains(['/', '\\', '@'])
        && !is_port(value)
        // `v1.2.3`, `2024-01-15`, `eu-west-1` and `localhost:3000`.
        && value.len() - count(u8::is_ascii_alphanumeric) <= value.len() / 6
}

/// Twelve to twenty-four plain words, as wallets give them out to write down.
pub fn is_phrase(value: &str) -> bool {
    let words: Vec<&str> = value.split(' ').collect();
    [12, 15, 18, 21, 24].contains(&words.len())
        && words.iter().all(|word| {
            (3..=8).contains(&word.len()) && word.bytes().all(|b| b.is_ascii_lowercase())
        })
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// Letters and digits that no generator made, but that look as if one had: the same for
    /// every run, and nowhere in this file as one piece.
    pub fn random(length: usize) -> String {
        const SYMBOLS: &[u8] = b"abcdefghijkmnpqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ23456789";
        let mut state = 0x2545_f491_4f6c_dd1d_u64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            SYMBOLS[(state % SYMBOLS.len() as u64) as usize] as char
        };
        (0..length).map(|_| next()).collect()
    }

    pub fn random_hex(length: usize) -> String {
        let text: String = random(length * 2)
            .bytes()
            .map(|byte| format!("{:x}", byte % 16))
            .collect();
        text[..length].to_owned()
    }

    #[test]
    fn names_in_words() {
        assert_eq!(words("apiKey"), ["api", "key"]);
        assert_eq!(words("API_KEY"), ["api", "key"]);
        assert_eq!(
            words("HTTPServer2.fooBar"),
            ["http", "server2", "foo", "bar"]
        );
        assert_eq!(words("x-api-key"), ["x", "api", "key"]);
        assert!(words("__").is_empty());
    }

    #[test]
    fn what_names_say() {
        for secret in [
            "API_KEY",
            "apiKey",
            "PRIVATE_KEY",
            "dbPassword",
            "AWS_SECRET_ACCESS_KEY",
            "STRIPE_WEBHOOK_SECRET",
            "GITHUB_TOKEN",
            "DEPLOYER_PK",
            "fromSecretKey",
            "Authorization",
            "client_secret",
            "MNEMONIC",
        ] {
            assert_eq!(name(secret), Name::Secret, "{secret}");
        }
        for open in [
            "PUBLIC_KEY",
            "NEXT_PUBLIC_API_KEY",
            "VITE_API_KEY",
            "REACT_APP_TOKEN",
            "AWS_ACCESS_KEY_ID",
            "TOKEN_ADDRESS",
            "tokenUrl",
            "PACKAGE_ID",
            "KEY_PATH",
            "secretName",
            "FAKE_TOKEN",
            "testPassword",
        ] {
            assert_eq!(name(open), Name::Open, "{open}");
        }
        for plain in ["PORT", "NODE_ENV", "ADMIN_CAP", "monkey", "keyboard", "x"] {
            assert_eq!(name(plain), Name::Plain, "{plain}");
        }
    }

    #[test]
    fn addresses_are_no_keys() {
        assert!(names_key("PRIVATE_KEY") && names_key("signerKey") && names_key("dbPassword"));
        assert!(!names_key("TOKEN") && !names_key("deployer") && !names_key("port"));
        for address in [
            format!("0x{}", random_hex(40)),
            format!("0x{}", random_hex(64)),
            random(44),
        ] {
            assert!(is_address(&address), "{address}");
        }
        assert!(!is_address(&random_hex(64)) && !is_address(&random(40)));
    }

    #[test]
    fn random_or_not() {
        for yes in [random(20), random(40), random_hex(32), random_hex(64)] {
            assert!(looks_random(&yes), "{yes}");
        }
        assert!(looks_random(&format!("0x{}", random_hex(64))));
        for no in [
            "production",
            "http://localhost:3000/api/v1/users",
            "getUserAccountByIdV2Handler",
            "my-service-account-name-v2",
            "2024-01-15T10:30:00.000Z",
            "v1.2.3-beta.4+build.5678",
            "ec2-12-34-56-78.compute-1.amazonaws.com",
            "123e4567-e89b-42d3-a456-426614174999",
            "your-api-key-goes-here-12345",
            "${API_TOKEN_FROM_THE_ENVIRONMENT_1_2}",
            "00000000000000000000000000000000",
            "aaaaaaaaaaaaaaaa1111111111111111",
            "/Users/me/projects/app1/data2/file3",
            "",
        ] {
            assert!(!looks_random(no), "{no}");
        }
        assert!(!looks_random(&random(19)));
        assert!(!looks_random(&format!("test{}", random(30))));
    }

    #[test]
    fn chosen_or_not() {
        for yes in ["hunter2hunter", "Tr0ub4dor&3", "s3cr3tP4ss"] {
            assert!(looks_chosen(yes), "{yes}");
        }
        for no in [
            "password",
            "postgres",
            "3000",
            "12345678",
            "localhost:3000",
            "v1.2.3",
            "eu-west-1",
            "2024-01-15",
            "me@host1.org",
            "a/b/c1/d2",
            "changeme1",
            "short1",
        ] {
            assert!(!looks_chosen(no), "{no}");
        }
    }

    #[test]
    fn phrases() {
        let words = ["apple", "brick", "cloud", "drift"];
        let phrase = |count: usize| {
            let list: Vec<&str> = words.iter().copied().cycle().take(count).collect();
            list.join(" ")
        };
        assert!(is_phrase(&phrase(12)) && is_phrase(&phrase(24)));
        assert!(!is_phrase(&phrase(11)) && !is_phrase(&phrase(13)));
        assert!(!is_phrase(&phrase(12).replace("apple", "Apple")));
        assert!(!is_phrase(&phrase(12).replace("apple", "extraordinary")));
    }
}
