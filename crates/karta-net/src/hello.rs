//! The first message of an encrypted connection (a TLS ClientHello) names the
//! site it is for. Large hosting networks serve many customers from the same
//! addresses, so a connection approved for one site could ask for another there.

use anyhow::{Context, bail, ensure};

/// Real ones are about 2 KB.
const MAX: usize = 64 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub struct Hello {
    /// The site it names; clients leave it out for a plain address.
    pub name: Option<String>,
    /// It also carries an encrypted name, which may be a different one.
    /// Chrome always sends one, with nothing in it.
    pub hidden: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum First {
    /// More bytes are needed.
    Part,
    /// Not an encrypted connection.
    Plain,
    Hello(Hello),
}

/// What the first bytes a client sent are. An error for a message that is
/// broken or could be read in two ways.
pub fn read(sent: &[u8]) -> anyhow::Result<First> {
    match sent {
        [] | [22] => return Ok(First::Part),
        [22, 3, ..] => {}
        _ => return Ok(First::Plain),
    }
    ensure!(sent.len() <= MAX, "the message is too long");
    // It may be spread over several records.
    let (mut rest, mut message) = (sent, Vec::new());
    loop {
        if let [kind, a, b, c, ..] = message[..] {
            ensure!(kind == 1, "not a first message");
            let len = u32::from_be_bytes([0, a, b, c]) as usize;
            ensure!(len <= MAX, "the message is too long");
            if message.len() >= 4 + len {
                return parse(&message[4..4 + len]).context("a broken message")?.map(First::Hello);
            }
        }
        if rest.len() < 5 {
            return Ok(First::Part);
        }
        ensure!(rest[0] == 22 && rest[1] == 3, "a broken message");
        let len = usize::from(u16::from_be_bytes([rest[3], rest[4]]));
        ensure!(len > 0, "a broken message");
        let Some(record) = rest.get(5..5 + len) else { return Ok(First::Part) };
        message.extend_from_slice(record);
        rest = &rest[5 + len..];
    }
}

/// `None`: it ends too early.
fn parse(mut m: &[u8]) -> Option<anyhow::Result<Hello>> {
    take(&mut m, 2 + 32)?; // version, random
    list(&mut m, 1)?; // session
    list(&mut m, 2)?; // ciphers
    list(&mut m, 1)?; // compression
    let mut hello = Hello { name: None, hidden: false };
    if m.is_empty() {
        return Some(Ok(hello));
    }
    let mut extensions = list(&mut m, 2)?;
    while !extensions.is_empty() {
        let kind = take(&mut extensions, 2)?;
        let mut body = list(&mut extensions, 2)?;
        match kind {
            [0, 0] => {
                let mut names = list(&mut body, 2)?;
                let host = take(&mut names, 1)? == [0];
                let name = list(&mut names, 2)?;
                let one = host && names.is_empty() && body.is_empty() && hello.name.is_none();
                match std::str::from_utf8(name) {
                    Ok(name) if one => hello.name = Some(name.into()),
                    _ => return Some(Err(anyhow::anyhow!("it names more than one site"))),
                }
            }
            [0xfe, 0x0d] => hello.hidden = true,
            _ => {}
        }
    }
    Some(Ok(hello))
}

fn take<'a>(from: &mut &'a [u8], n: usize) -> Option<&'a [u8]> {
    let (taken, rest) = from.split_at_checked(n)?;
    *from = rest;
    Some(taken)
}

/// Bytes with their length in front, itself `size` bytes long.
fn list<'a>(from: &mut &'a [u8], size: usize) -> Option<&'a [u8]> {
    let len = take(from, size)?.iter().fold(0, |n, b| n << 8 | usize::from(*b));
    take(from, len)
}

/// Whether a connection approved for `host` may start with this. An error says why not.
pub fn check(hello: &Hello, host: &str, allow_hidden: bool) -> anyhow::Result<()> {
    let host = host.trim_matches(['[', ']']).trim_end_matches('.');
    match &hello.name {
        Some(name) if name.trim_end_matches('.').eq_ignore_ascii_case(host) => {}
        Some(name) => {
            let name: String = name.chars().filter(|c| c.is_ascii_graphic()).take(80).collect();
            bail!("the connection asked for {name} instead")
        }
        None if host.parse::<std::net::IpAddr>().is_ok() => {}
        None => bail!("the connection doesn't say which site it is for"),
    }
    ensure!(allow_hidden || !hello.hidden, "the connection may ask for another site in secret");
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn sized(size: usize, body: &[u8]) -> Vec<u8> {
        [&body.len().to_be_bytes()[8 - size..], body].concat()
    }
    fn extension(kind: [u8; 2], body: &[u8]) -> Vec<u8> {
        [&kind[..], &sized(2, body)].concat()
    }
    fn named(name: &str) -> Vec<u8> {
        extension([0, 0], &sized(2, &[&[0][..], &sized(2, name.as_bytes())].concat()))
    }
    fn message(extensions: &[Vec<u8>]) -> Vec<u8> {
        let body =
            [&[3, 3][..], &[7; 32], &[0], &sized(2, &[19, 1]), &[1, 0], &sized(2, &extensions.concat())];
        [&[1][..], &sized(3, &body.concat())].concat()
    }
    fn records(message: &[u8], each: usize) -> Vec<u8> {
        message.chunks(each).flat_map(|c| [&[22, 3, 1][..], &sized(2, c)].concat()).collect()
    }
    /// A first message for this site.
    pub(crate) fn hello_for(name: &str) -> Vec<u8> {
        records(&message(&[extension([0, 43], &[2, 3, 4]), named(name)]), 9999)
    }

    #[test]
    fn finds_the_name_however_it_is_cut() {
        let m = message(&[extension([0, 43], &[2, 3, 4]), named("a.example"), extension([0xfe, 0x0d], &[1])]);
        for each in [1, 7, 9999] {
            let sent = records(&m, each);
            for n in 0..sent.len() {
                assert_eq!(read(&sent[..n]).unwrap(), First::Part, "{n} of {}", sent.len());
            }
            let hello = Hello { name: Some("a.example".into()), hidden: true };
            assert_eq!(read(&sent).unwrap(), First::Hello(hello));
        }
        assert_eq!(read(b"GET / HTTP/1.1").unwrap(), First::Plain);
    }

    #[test]
    fn refuses_what_could_be_read_in_two_ways() {
        let two = extension(
            [0, 0],
            &sized(2, &[&[0][..], &sized(2, b"a.example"), &[0], &sized(2, b"b.example")].concat()),
        );
        for m in [message(&[named("a.example"), named("b.example")]), message(&[two])] {
            assert!(read(&records(&m, 9999)).is_err());
        }
        let mut short = message(&[named("a.example")]);
        short[45] = 0xff; // a length past the end
        assert!(read(&records(&short, 9999)).is_err());
        assert!(read(&[22, 3, 1, 0, 0]).is_err());
        assert!(read(&records(&[1, 0xff, 0xff, 0xff], 9999)).is_err());
    }

    #[test]
    fn only_for_the_approved_site() {
        let hello = |name: Option<&str>, hidden| Hello { name: name.map(Into::into), hidden };
        assert!(check(&hello(Some("A.Example"), true), "a.example.", true).is_ok());
        assert!(check(&hello(Some("a.example"), true), "a.example", false).is_err());
        assert!(check(&hello(Some("b.example"), false), "a.example", true).is_err());
        assert!(check(&hello(None, false), "a.example", true).is_err());
        assert!(check(&hello(None, false), "[::1]", true).is_ok());
        assert!(check(&hello(Some("b.example"), false), "1.1.1.1", true).is_err());
    }
}
