//! Keys and tokens that one line of text gives away: by the mark of who hands them out, by their
//! form, or by a random value beside a name that calls it a secret.

use protocol::SecretKind;

use super::shape::{self, Name};

/// What was found, for the report: the kind, and the form of the key or the name of the variable.
pub type Found = (SecretKind, String);

struct Marked {
    start: &'static str,
    body: fn(u8) -> bool,
    least: usize,
    /// Exactly `least` long.
    exact: bool,
    name: &'static str,
}

const fn marked(
    start: &'static str,
    body: fn(u8) -> bool,
    least: usize,
    name: &'static str,
) -> Marked {
    Marked {
        start,
        body,
        least,
        exact: false,
        name,
    }
}

fn alnum(b: u8) -> bool {
    b.is_ascii_alphanumeric()
}

fn word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn small(b: u8) -> bool {
    b.is_ascii_lowercase() || b.is_ascii_digit()
}

fn capital(b: u8) -> bool {
    b.is_ascii_uppercase() || b.is_ascii_digit()
}

/// Sign-ins and keys that begin with the mark of the service.
const MARKED: [Marked; 24] = [
    marked("sk-ant-", word, 40, "Anthropic key"),
    marked("sk-proj-", word, 40, "OpenAI key"),
    marked("ghp_", alnum, 36, "GitHub token"),
    marked("gho_", alnum, 36, "GitHub token"),
    marked("ghu_", alnum, 36, "GitHub token"),
    marked("ghs_", alnum, 36, "GitHub token"),
    marked("ghr_", alnum, 36, "GitHub token"),
    marked("github_pat_", word, 40, "GitHub token"),
    marked("glpat-", word, 20, "GitLab token"),
    marked("npm_", alnum, 36, "npm token"),
    marked("tskey-", word, 24, "Tailscale key"),
    marked("xoxb-", word, 24, "Slack token"),
    marked("xoxp-", word, 24, "Slack token"),
    marked("xoxa-", word, 24, "Slack token"),
    marked("xoxr-", word, 24, "Slack token"),
    marked("xoxs-", word, 24, "Slack token"),
    marked("AIza", word, 35, "Google API key"),
    marked("sk_live_", alnum, 20, "Stripe key"),
    marked("rk_live_", alnum, 20, "Stripe key"),
    marked("whsec_", alnum, 24, "Stripe webhook secret"),
    marked("suiprivkey1", small, 50, "Sui private key"),
    marked("xprv", shape::is_base58, 100, "extended private key"),
    Marked {
        exact: true,
        ..marked("AKIA", capital, 16, "AWS access key")
    },
    Marked {
        exact: true,
        ..marked("ASIA", capital, 16, "AWS access key")
    },
];
const PEM_BEGIN: &str = "-----BEGIN ";
const PEM_END: &str = "PRIVATE KEY-----";
/// The words in it.
const PEM_KIND: &str = "PRIVATE KEY";
const PEM_KEY: &str = "private key";
const HEX_KEY: &str = PEM_KEY;
const SOLANA_KEY: &str = "Solana secret key";
const SOLANA_PAIR: &str = "Solana keypair";
const PHRASE: &str = "recovery phrase";
const WEB_TOKEN: &str = "JSON Web Token";
const BEARER: &str = "bearer token";
const ADDRESS_PASSWORD: &str = "password in an address";
const ADDRESS_TOKEN: &str = "token in an address";
/// The first digits of the keys that Anvil and Hardhat give to everybody for tests.
const PUBLISHED: [&str; 3] = ["ac0974bec39a17e3", "59c6995e998f97a5", "5de4111afa1a4b94"];
const SIGNATURE_WORDS: [&str; 7] = [
    "sig",
    "signature",
    "signatures",
    "tx",
    "txn",
    "transaction",
    "txid",
];
/// Longer than 64 numbers of a byte each, however they are spaced.
const MAX_ARRAY: usize = 640;
/// How far before a value its name is looked for.
const NAME_REACH: usize = 80;
const NAMES: usize = 4;
/// Stands for a name that may be part of another value, and so is not shown.
const UNSURE: &str = "a variable";

/// How many bytes from the start are all `is`.
fn run(text: &str, is: fn(u8) -> bool) -> usize {
    text.bytes().take_while(|b| is(*b)).count()
}

/// Whether something that begins at `at` is not the rest of a longer word.
fn begins_word(line: &str, at: usize) -> bool {
    !line[..at].bytes().next_back().is_some_and(alnum)
}

fn by_mark(line: &str, found: &mut Vec<Found>) {
    for mark in &MARKED {
        // Not again from within the same one, or a long line would take forever.
        let mut end = 0;
        for (at, _) in line.match_indices(mark.start) {
            if at < end || !begins_word(line, at) {
                continue;
            }
            let body = &line[at + mark.start.len()..];
            let length = run(body, mark.body);
            end = at + mark.start.len() + length;
            let fits = if mark.exact {
                length == mark.least
            } else {
                length >= mark.least
            };
            if fits && !shape::is_placeholder(&body[..length]) {
                found.push((SecretKind::Key, mark.name.into()));
            }
        }
    }
}

/// Where the first line of a key in PEM form ends, such as `-----BEGIN RSA PRIVATE KEY-----`.
/// The key itself follows, on this line or on the next ones.
pub fn pem_begin(line: &str) -> Option<usize> {
    line.match_indices(PEM_BEGIN).find_map(|(at, _)| {
        let begin = at + PEM_BEGIN.len();
        // Such as `RSA ` or `OPENSSH `, and nothing else.
        let sort = run(&line[begin..], |b| b.is_ascii_uppercase() || b == b' ');
        let end = (begin + sort).checked_sub(PEM_KIND.len())?;
        (end >= begin && sort <= 30 + PEM_KIND.len() && line[end..].starts_with(PEM_END))
            .then(|| end + PEM_END.len())
    })
}

/// Whether the text has what a key in PEM form consists of.
pub fn has_pem_body(text: &str) -> bool {
    let is_body = |b: u8| b.is_ascii_alphanumeric() || b == b'+' || b == b'/' || b == b'=';
    text.as_bytes()
        .chunk_by(|a, b| is_body(*a) == is_body(*b))
        .any(|part| is_body(part[0]) && part.len() >= 40)
}

fn web_tokens(line: &str, found: &mut Vec<Found>) {
    let mut end = 0;
    for (at, _) in line.match_indices("eyJ") {
        if at < end || !begins_word(line, at) {
            continue;
        }
        let head = run(&line[at..], word);
        end = at + head;
        let Some(rest) = line[at + head..].strip_prefix('.') else {
            continue;
        };
        let claims = run(rest, word);
        let Some(signature) = rest[claims..].strip_prefix('.') else {
            continue;
        };
        if head >= 10 && claims >= 10 && rest.starts_with("eyJ") && run(signature, word) >= 20 {
            found.push((SecretKind::Key, WEB_TOKEN.into()));
        }
    }
}

/// `scheme://user:password@host`, or a token in place of both.
fn addresses(line: &str, found: &mut Vec<Found>) {
    for (at, _) in line.match_indices("://") {
        let rest = &line[at + 3..];
        let ends = |c: char| c.is_whitespace() || "/?#\"'`<>),;".contains(c);
        let host = &rest[..rest.find(ends).unwrap_or(rest.len())];
        let Some((user, _)) = host.rsplit_once('@') else {
            continue;
        };
        match user.split_once(':') {
            Some((_, password))
                if shape::looks_chosen(password) || shape::looks_random(password) =>
            {
                found.push((SecretKind::Key, ADDRESS_PASSWORD.into()));
            }
            None if shape::looks_random(user) => {
                found.push((SecretKind::Key, ADDRESS_TOKEN.into()));
            }
            _ => {}
        }
    }
}

fn bearers(line: &str, found: &mut Vec<Found>) {
    for (at, start) in line.match_indices("Bearer ") {
        let rest = &line[at + start.len()..];
        let is_token = |b: u8| word(b) || b".~+/=".contains(&b);
        let token = &rest[..run(rest, is_token)];
        if shape::looks_random(token) {
            found.push((SecretKind::Key, BEARER.into()));
        }
    }
}

/// A whole secret key of Solana, which is 64 bytes and so 86 to 88 characters, wherever it is.
/// The signature of a transaction has the same form, but is called one.
fn long_keys(line: &str, found: &mut Vec<Found>) {
    let has = |part: &[u8], is: fn(&u8) -> bool| part.iter().any(is);
    let is_key = |part: &&[u8]| {
        (86..=88).contains(&part.len())
            && part.iter().all(|b| shape::is_base58(*b))
            && has(part, u8::is_ascii_digit)
            && has(part, u8::is_ascii_uppercase)
            && has(part, u8::is_ascii_lowercase)
    };
    let mut at = 0;
    for part in line.as_bytes().chunk_by(|a, b| alnum(*a) == alnum(*b)) {
        let begin = at;
        at += part.len();
        if !is_key(&part) {
            continue;
        }
        let is_signature = names_before(line, begin).iter().any(|name| {
            let words = shape::words(name);
            let is_one = |word: &String| SIGNATURE_WORDS.contains(&word.as_str());
            words.iter().any(is_one)
        });
        if !is_signature {
            found.push((SecretKind::Key, SOLANA_KEY.into()));
        }
    }
}

/// The names that stand before a value, the nearest last: of the variable or field that gets
/// it, and of what it passes through on the way, as in `Keypair.fromSecretKey(decode("..."))`.
fn names_before(line: &str, at: usize) -> Vec<&str> {
    let mut from = at.saturating_sub(NAME_REACH);
    while !line.is_char_boundary(from) {
        from += 1;
    }
    let before = &line[from..at];
    // Another value of the same list or statement has a name of its own.
    let before = before.rsplit([',', ';']).next().unwrap_or(before);
    // So has the value of an option, and what stands before it may be a password.
    let is_option = |at: &usize| {
        let next = before.as_bytes().get(at + 2);
        next.is_some_and(|b| b.is_ascii_alphabetic() || *b == b'-')
    };
    let options = before.match_indices(" -").map(|(at, _)| at);
    let before = &before[options.filter(is_option).last().unwrap_or(0)..];
    let is_name =
        |part: &&str| part.bytes().any(|b| b.is_ascii_alphabetic()) && !shape::looks_random(part);
    let parts = before.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'));
    let names: Vec<&str> = parts.filter(is_name).collect();
    names[names.len().saturating_sub(NAMES)..].to_vec()
}

struct Value<'a> {
    text: &'a str,
    /// Where it begins in the line, with its quote if it has one.
    at: usize,
}

/// What the line has in quotes, and in a file of settings also what follows `=` or `:` bare.
fn values(line: &str, is_settings: bool) -> Vec<Value<'_>> {
    let mut values = Vec::new();
    let bytes = line.as_bytes();
    let mut at = 0;
    let mut bare = is_settings;
    // Those of a kind that is not closed any more, such as all of `\"a\": \"b\"`. To look for the
    // end again from each of them would take forever in a long line.
    let mut unclosed = Vec::new();
    while at < bytes.len() {
        let byte = bytes[at];
        if matches!(byte, b'"' | b'\'' | b'`') && !unclosed.contains(&byte) {
            let mut end = at + 1;
            while end < bytes.len() && bytes[end] != byte {
                end += if bytes[end] == b'\\' { 2 } else { 1 };
            }
            if end < bytes.len() {
                values.push(Value {
                    text: &line[at + 1..end],
                    at,
                });
                at = end;
            } else {
                unclosed.push(byte);
            }
        } else if bare && (byte == b'=' || (byte == b':' && bytes.get(at + 1) == Some(&b' '))) {
            // Only the first one: the rest belongs to the value.
            bare = false;
            let rest = &line[at + 1..];
            let text = rest.split(" #").next().unwrap_or(rest).trim();
            if !text.is_empty() && !text.starts_with(['"', '\'', '`']) {
                values.push(Value { text, at: at + 1 });
            }
        }
        at += 1;
    }
    values
}

/// 32 bytes in hexadecimal, as the keys of Ethereum and many others are written.
fn hex_key(value: &str) -> Option<&str> {
    let hex = value.strip_prefix("0x").unwrap_or(value);
    (hex.len() == 64 && shape::is_hex(hex)).then_some(hex)
}

/// A key that the tools for tests give to everybody.
pub fn is_published(value: &str) -> bool {
    hex_key(value).is_some_and(|hex| PUBLISHED.contains(&hex[..16].to_ascii_lowercase().as_str()))
}

fn by_name(line: &str, is_settings: bool, found: &mut Vec<Found>) {
    for value in values(line, is_settings) {
        let names = names_before(line, value.at);
        // The nearest one says what the value is.
        if names
            .last()
            .is_none_or(|name| shape::name(name) == Name::Open)
        {
            continue;
        }
        let Some(name) = names
            .iter()
            .rev()
            .find(|name| shape::name(name) == Name::Secret)
        else {
            continue;
        };
        // As in `Authorization: Bearer ...`, which is looked at by itself.
        let text = value.text;
        if text.starts_with("Bearer ") {
            continue;
        }
        if shape::is_address(text) && !shape::names_key(name) {
            continue;
        }
        if shape::is_phrase(text) {
            found.push((SecretKind::Key, PHRASE.into()));
        } else if hex_key(text).is_some() {
            if !is_published(text) {
                found.push((SecretKind::Key, HEX_KEY.into()));
            }
        } else if shape::looks_random(text) {
            let name = if shape::can_be_shown(name) {
                name
            } else {
                UNSURE
            };
            found.push((SecretKind::Assigned, name.to_owned()));
        }
    }
}

/// 64 numbers of a byte each in brackets: a keypair of Solana as its tools save it.
fn byte_arrays(line: &str, found: &mut Vec<Found>) {
    for (at, _) in line.match_indices('[') {
        let near = &line.as_bytes()[at..line.len().min(at + MAX_ARRAY)];
        let Some(end) = near.iter().position(|b| *b == b']') else {
            continue;
        };
        let inner = &line[at + 1..at + end];
        let numbers = inner.split(',').map(|n| n.trim().parse::<u8>());
        if numbers.clone().count() != 64 || numbers.clone().any(|n| n.is_err()) {
            continue;
        }
        let alone = line.trim().trim_end_matches(',') == &line[at..=at + end];
        let names = names_before(line, at);
        if alone || names.iter().any(|name| shape::name(name) == Name::Secret) {
            found.push((SecretKind::Key, SOLANA_PAIR.into()));
        }
    }
}

/// All that one line gives away, each kind once. A key in PEM form goes over several lines and
/// is not among them: see [`pem_begin`].
pub fn find(line: &str, is_settings: bool) -> Vec<Found> {
    let mut found = Vec::new();
    by_mark(line, &mut found);
    web_tokens(line, &mut found);
    addresses(line, &mut found);
    bearers(line, &mut found);
    long_keys(line, &mut found);
    byte_arrays(line, &mut found);
    let mut named = Vec::new();
    by_name(line, is_settings, &mut named);
    // A value whose form is known is not also one that only looks random.
    let is_known = !found.is_empty();
    found.extend(
        named
            .into_iter()
            .filter(|(kind, _)| !is_known || *kind != SecretKind::Assigned),
    );
    found.sort();
    found.dedup();
    found
}

/// The words for a key in PEM form.
pub fn pem() -> Found {
    (SecretKind::Key, PEM_KEY.into())
}

#[cfg(test)]
mod tests {
    use super::super::shape::tests::{random, random_hex};
    use super::*;

    fn keys(line: &str) -> Vec<String> {
        let found = find(line, false);
        found.into_iter().map(|(_, name)| name).collect()
    }

    #[test]
    fn marks_of_those_who_hand_them_out() {
        for (start, body, name) in [
            ("sk-ant-", format!("api03-{}", random(80)), "Anthropic key"),
            ("ghp_", random(36), "GitHub token"),
            (
                "github_pat_",
                format!("{}_{}", random(22), random(59)),
                "GitHub token",
            ),
            ("npm_", random(36), "npm token"),
            (
                "tskey-",
                format!("auth-{}-{}", random(12), random(32)),
                "Tailscale key",
            ),
            (
                "xoxb-",
                format!("{}-{}", random(12), random(24)),
                "Slack token",
            ),
            ("AIza", random(35), "Google API key"),
            ("sk_live_", random(24), "Stripe key"),
            ("suiprivkey1", random(58).to_lowercase(), "Sui private key"),
            ("AKIA", random(16).to_uppercase(), "AWS access key"),
        ] {
            let token = format!("{start}{body}");
            assert_eq!(keys(&format!("const t = \"{token}\";")), [name], "{start}");
            assert_eq!(keys(&format!("TOKEN={token}")), [name], "{start}");
            // Part of a longer word, or too short to be one.
            assert!(keys(&format!("x{token}")).is_empty(), "{start}");
            let short = &token[..start.len() + 10];
            assert!(
                keys(&format!("see {short} and so on")).is_empty(),
                "{start}"
            );
        }
        // What only looks like one.
        for line in [
            "token: ghp_xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx".to_owned(),
            "export GITHUB_TOKEN=ghp_YOUR_TOKEN_HERE".to_owned(),
            format!("AKIA{}", random(20).to_uppercase()),
            "npm_config_registry=https://registry.npmjs.org/".to_owned(),
            "the sk-ant- keys begin like this".to_owned(),
        ] {
            assert!(keys(&line).is_empty(), "{line}");
        }
    }

    #[test]
    fn keys_in_pem_form() {
        let begin = format!("{PEM_BEGIN}OPENSSH {PEM_END}");
        assert_eq!(pem_begin(&begin), Some(begin.len()));
        assert_eq!(
            pem_begin(&format!("key = \"{PEM_BEGIN}{PEM_END}\\n")),
            Some(7 + PEM_BEGIN.len() + PEM_END.len())
        );
        // Code that looks for one, and a certificate.
        assert_eq!(
            pem_begin("line.contains(\"-----BEGIN\") && line.contains(\"PRIVATE KEY\")"),
            None
        );
        assert_eq!(pem_begin("-----BEGIN [A-Z ]{0,30}PRIVATE KEY-----"), None);
        assert_eq!(pem_begin("-----BEGIN CERTIFICATE-----"), None);
        assert!(has_pem_body(&random(64)));
        assert!(!has_pem_body("\\n\";") && !has_pem_body("..."));
    }

    #[test]
    fn other_forms() {
        let jwt = format!("eyJ{}.eyJ{}.{}", random(20), random(40), random(43));
        assert_eq!(keys(&format!("auth = '{jwt}'")), ["JSON Web Token"]);
        assert!(keys(&format!("eyJ{}.{}", random(20), random(43))).is_empty());

        let password = format!("{}9", random(11));
        let address = format!("postgres://app:{password}@db.internal:5432/app");
        assert_eq!(keys(&address), ["password in an address"]);
        let token = format!("https://{}@github.com/me/app.git", random(40));
        assert_eq!(keys(&token), ["token in an address"]);
        for line in [
            "postgres://postgres:postgres@localhost:5432/app",
            "https://user:${TOKEN}@github.com/me/app.git",
            "https://me:<password>@host/x",
            "git@github.com:me/app.git",
            "see https://example.com/a@b and mailto://me@example.com",
        ] {
            assert!(keys(line).is_empty(), "{line}");
        }

        let bearer = format!("curl -H \"Authorization: Bearer {}\"", random(40));
        assert_eq!(keys(&bearer), ["bearer token"]);
        assert!(keys("Authorization: Bearer ${TOKEN}").is_empty());
        assert!(keys("headers: { Authorization: `Bearer ${token}` }").is_empty());

        let solana: String = random(87);
        assert_eq!(keys(&format!("[\"{solana}\"]")), ["Solana secret key"]);
        assert!(keys(&random(120)).is_empty());
        for line in [
            format!("https://explorer.solana.com/tx/{solana}"),
            format!("const signature = \"{solana}\";"),
        ] {
            assert!(keys(&line).is_empty(), "{line}");
        }
    }

    #[test]
    fn values_by_their_names() {
        let hex = random_hex(64);
        for line in [
            format!("PRIVATE_KEY=0x{hex}"),
            format!("const deployerPk: string = \"{hex}\";"),
            format!("let wallet = Wallet::from_private_key(hex::decode(\"{hex}\"))"),
            format!("{{\"public_key\": \"abc\", \"secret_key\": \"{hex}\"}}"),
        ] {
            let is_settings = line.starts_with("PRIVATE");
            let found = find(&line, is_settings);
            assert_eq!(found, [(SecretKind::Key, "private key".into())], "{line}");
        }
        // The same digits under a name that says they are no key, or under none.
        for line in [
            format!("const PACKAGE_ID = \"0x{hex}\";"),
            format!("const txHash = \"{hex}\";"),
            format!("const PUBLIC_KEY = \"{hex}\";"),
            format!("echo \"{hex}  file.tar.gz\" | sha256sum -c -"),
            format!("{{\"secret_key\": \"abc\", \"public_key\": \"{hex}\"}}"),
            format!("checksum(publicKey, \"{hex}\")"),
            format!("const TOKEN = \"0x{hex}\";"),
            format!("const usdcToken = \"0x{}\";", &hex[..40]),
            format!("const token = \"{}\";", random(44)),
            format!("const PRIVATE_KEY = \"0x{}{}\";", PUBLISHED[0], &hex[16..]),
        ] {
            assert!(find(&line, false).is_empty(), "{line}");
        }

        let value = random(32);
        for (line, name) in [
            (format!("const apiKey = \"{value}\";"), "apiKey"),
            (format!("  client_secret: '{value}',"), "client_secret"),
            (format!("\"password\": \"{value}\""), "password"),
            (
                format!("const t = process.env.API_TOKEN || \"{value}\";"),
                "API_TOKEN",
            ),
        ] {
            let found = find(&line, false);
            assert_eq!(found, [(SecretKind::Assigned, name.into())], "{line}");
        }
        for line in [
            format!("const apiKeyId = \"{value}\";"),
            format!("const FAKE_TOKEN = \"{value}\";"),
            format!("const label = \"{value}\";"),
            "const apiKey = process.env.API_KEY;".to_owned(),
            "const token = \"your-token-goes-here-123456\";".to_owned(),
            "password: \"correct horse battery staple\"".to_owned(),
            // Without quotes it is code, unless the file is one of settings.
            format!("apiKey = {value}"),
        ] {
            assert!(find(&line, false).is_empty(), "{line}");
        }

        // Bare values count in files of settings.
        for (line, name) in [
            (format!("STRIPE_SECRET_KEY={value}"), "STRIPE_SECRET_KEY"),
            (
                format!("export API_TOKEN={value} # for the build"),
                "API_TOKEN",
            ),
            (format!("  api_key: {value}"), "api_key"),
            (
                format!("//registry.example.org/:_authToken={value}"),
                "_authToken",
            ),
        ] {
            let found = find(&line, true);
            assert_eq!(found, [(SecretKind::Assigned, name.into())], "{line}");
        }
        for line in [
            "API_KEY=".to_owned(),
            "API_KEY=your-api-key".to_owned(),
            "API_KEY=${API_KEY}".to_owned(),
            "NODE_ENV=production".to_owned(),
            format!("NEXT_PUBLIC_API_KEY={value}"),
            format!("BUILD_ID={value}"),
        ] {
            assert!(find(&line, true).is_empty(), "{line}");
        }
    }

    #[test]
    fn phrases_and_keypairs() {
        let words = ["apple", "brick", "cloud", "drift", "ember", "frost"];
        let phrase = words.repeat(2).join(" ");
        let found = find(&format!("MNEMONIC=\"{phrase}\""), true);
        assert_eq!(found, [(SecretKind::Key, "recovery phrase".into())]);
        assert!(find(&format!("title = \"{phrase}\""), true).is_empty());

        let bytes: Vec<String> = (0..64).map(|n| (n * 3 + 7).to_string()).collect();
        let array = format!("[{}]", bytes.join(", "));
        assert_eq!(keys(&array), ["Solana keypair"]);
        assert_eq!(
            keys(&format!("const secretKey = new Uint8Array({array});")),
            ["Solana keypair"]
        );
        assert!(keys(&format!("const signature = {array};")).is_empty());
        assert!(keys(&format!("[{}]", bytes[..32].join(","))).is_empty());
    }

    #[test]
    fn another_value_is_never_shown_as_a_name() {
        let value = random(33);
        for (line, other) in [
            (format!("run \"sk-{}\" \"{value}\"", random(48)), random(48)),
            (
                format!("go key-{} \"{value}\"", random_hex(32)),
                random_hex(32),
            ),
            (
                format!("curl -u admin:MySecret -d \"{value}\""),
                "MySecret".into(),
            ),
            // A piece of a key with `Sk` in it, as it is cut at a `+`.
            (
                format!("A=\"x+aQ9Sk8Zt4LmW+y\" B=\"{value}\""),
                "aQ9Sk8Zt4LmW".into(),
            ),
            (
                format!("A=\"x+aQwSkRtZbLmW+y\" B=\"{value}\""),
                "aQwSkRtZbLmW".into(),
            ),
        ] {
            for (_, name) in find(&line, false) {
                assert!(!name.contains(&other[..8]), "{name}");
            }
        }
        // The value itself is still found.
        let found = find(&format!("api-key: \"{value}\""), false);
        assert_eq!(found, [(SecretKind::Assigned, "api-key".into())]);
    }

    #[test]
    fn long_lines_take_no_time() {
        for part in [
            "{\\\"a\\\":\\\"b\\\"}",
            "AIza",
            "sk-ant-",
            "eyJ-",
            "-----BEGIN ",
            "http://a.b/c ",
            "Bearer ",
            "[",
        ] {
            let line = part.repeat((1 << 20) / part.len());
            let begin = std::time::Instant::now();
            find(&line, true);
            // Without care it is minutes.
            assert!(begin.elapsed().as_secs() < 10, "{part}");
        }
    }
}
