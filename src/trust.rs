//! Which receivers the user trusts, like ssh's `known_hosts`.
//!
//! A receiver is identified by its Ed25519 key. `known_receivers` holds one
//! line per receiver: `ed25519 <key in hex> <name>`. A new receiver must be
//! confirmed once, by its PIN or by the user; a known name with another key is
//! refused. `identity` holds our own key, by which receivers recognize us.

use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{IsTerminal, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use ed25519_dalek::SigningKey;

use crate::proto::{Target, Trust, random};

const KEY_TYPE: &str = "ed25519";

type Key = [u8; 32];

/// The file `known_receivers`.
struct Known {
    /// `None`: no home directory, nothing is stored.
    path: Option<PathBuf>,
    entries: Vec<(Key, String)>,
}

impl Known {
    fn load(dir: Option<&Path>) -> Result<Self> {
        let path = dir.map(|d| d.join("known_receivers"));
        let text = match &path {
            Some(p) => read_if_exists(p)?.unwrap_or_default(),
            None => String::new(),
        };
        Ok(Self {
            path,
            entries: text.lines().filter_map(parse_line).collect(),
        })
    }

    fn keys_of<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Key> {
        self.entries
            .iter()
            .filter(move |(_, n)| same_name(n, name))
            .map(|(k, _)| k)
    }

    fn name_of(&self, key: &Key) -> Option<&str> {
        let entry = self.entries.iter().find(|(k, _)| k == key)?;
        Some(&entry.1)
    }

    fn add(&mut self, key: &Key, name: &str) -> Result<()> {
        self.entries.push((*key, name.to_string()));
        let path = self.path.as_ref().context("no home directory")?;
        create_parent(path)?;
        let old = read_if_exists(path)?.unwrap_or_default();
        let newline = if old.is_empty() || old.ends_with('\n') {
            ""
        } else {
            "\n"
        };
        let line = format!("{newline}{KEY_TYPE} {} {name}\n", hex(key));
        OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .open(path)
            .and_then(|mut f| f.write_all(line.as_bytes()))
            .with_context(|| format!("cannot write {}", path.display()))
    }

    /// Remove all keys of this name; returns how many there were.
    fn forget(&mut self, name: &str) -> Result<usize> {
        let count = self.keys_of(name).count();
        let Some(path) = self.path.as_ref().filter(|_| count > 0) else {
            return Ok(0);
        };
        // the file may be a link, e.g. into a repository of dotfiles
        let path = fs::canonicalize(path)?;
        let kept: String = fs::read_to_string(&path)?
            .lines()
            .filter(|l| parse_line(l).is_none_or(|(_, n)| !same_name(&n, name)))
            .map(|l| format!("{l}\n"))
            .collect();
        let new = path.with_extension("new");
        write_private(&new, &kept)?;
        fs::rename(&new, &path).with_context(|| format!("cannot write {}", path.display()))?;
        self.entries.retain(|(_, n)| !same_name(n, name));
        Ok(count)
    }
}

/// [`Trust`] with the user's files, asking on the terminal.
pub struct User {
    known: Known,
    own_key: SigningKey,
    name: String,
    /// The user gave an address instead of a name.
    by_address: bool,
    accept_new: bool,
    warned: bool,
}

impl User {
    /// `accept_new`: trust unknown receivers without asking.
    pub fn new(target: &Target, accept_new: bool) -> Result<Self> {
        let dir = config_dir();
        let own_key = own_key(dir.as_deref()).unwrap_or_else(|e| {
            eprintln!("warning: cannot keep our key, receivers will not recognize us: {e:#}");
            SigningKey::from_bytes(&random())
        });
        Ok(Self {
            known: Known::load(dir.as_deref())?,
            own_key,
            name: clean(&target.name),
            by_address: target.by_address,
            accept_new,
            warned: false,
        })
    }
}

impl Trust for User {
    fn own_key(&self) -> SigningKey {
        self.own_key.clone()
    }

    fn is_known(&self, key: &Key) -> Result<bool> {
        let name = &self.name;
        let mut keys = self.known.keys_of(name).peekable();
        if keys.peek().is_some() {
            if keys.any(|k| k == key) {
                return Ok(true);
            }
            bail!(
                "the key of {name:?} has CHANGED: this may be another device posing as it.\n\
                 If you know why (e.g. UxPlay was reinstalled), forget the old key:\n  \
                 uxcast forget {name:?}\n\
                 Key it sent:\n{}",
                for_comparison(key)
            );
        }
        // an address promises no name, and UxPlay's port changes
        match self.known.name_of(key) {
            Some(known_as) if self.by_address => {
                println!("{name} is known as {known_as:?}");
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    fn confirm(&mut self, key: &Key) -> Result<()> {
        if self.accept_new {
            self.remember(key);
            return Ok(());
        }
        let name = &self.name;
        eprintln!(
            "{name:?} is not a known receiver. Its key:\n{}",
            for_comparison(key)
        );
        if let Some(other) = self.known.name_of(key) {
            eprintln!("This key is already known as {other:?}.");
        }
        let answer = ask(
            "Trust it from now on (yes/no)? ",
            "confirm the receiver once in a terminal, or use --accept-new",
        )?;
        if !answer.eq_ignore_ascii_case("yes") {
            bail!("receiver not trusted");
        }
        self.remember(key);
        Ok(())
    }

    fn ask_pin(&mut self) -> Result<String> {
        let prompt = format!("PIN shown by {:?}: ", self.name);
        ask(&prompt, "enter the receiver's PIN once in a terminal")
    }

    fn remember(&mut self, key: &Key) {
        if self.known.keys_of(&self.name).any(|k| k == key) {
            return;
        }
        match self.known.add(key, &self.name) {
            Ok(()) => println!("{:?} is now a known receiver", self.name),
            Err(e) => eprintln!("warning: cannot remember the receiver: {e:#}"),
        }
    }

    fn warn_guessable(&mut self) {
        if !self.warned {
            eprintln!(
                "warning: {:?} has a key that others can compute, so they can pose as it; \
                 start UxPlay with -key",
                self.name
            );
        }
        self.warned = true;
    }
}

/// `uxcast known`
pub fn list() -> Result<()> {
    let known = Known::load(config_dir().as_deref())?;
    if known.entries.is_empty() {
        eprintln!("no known receivers");
    }
    for (key, name) in &known.entries {
        println!("{}  {name}", hex(key));
    }
    Ok(())
}

/// `uxcast forget`
pub fn forget(name: &str) -> Result<()> {
    let mut known = Known::load(config_dir().as_deref())?;
    if known.forget(name)? == 0 {
        bail!("{name:?} is not a known receiver");
    }
    println!("forgot {name:?}");
    Ok(())
}

fn ask(prompt: &str, without_terminal: &str) -> Result<String> {
    let stdin = std::io::stdin();
    if !stdin.is_terminal() {
        bail!("unknown receiver: {without_terminal}");
    }
    eprint!("{prompt}");
    let mut line = String::new();
    stdin.read_line(&mut line)?;
    Ok(line.trim().to_string())
}

fn config_dir() -> Option<PathBuf> {
    let absolute = |var| {
        std::env::var_os(var)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    absolute("XDG_CONFIG_HOME")
        .or_else(|| Some(absolute("HOME")?.join(".config")))
        .map(|d| d.join("uxcast"))
}

/// Our own key; created at first use.
fn own_key(dir: Option<&Path>) -> Result<SigningKey> {
    let path = dir.context("no home directory")?.join("identity");
    if let Some(text) = read_if_exists(&path)? {
        let key = parse_key(text.trim())
            .with_context(|| format!("{} does not contain a key", path.display()))?;
        return Ok(SigningKey::from_bytes(&key));
    }
    let key = SigningKey::from_bytes(&random());
    create_parent(&path)?;
    write_private(&path, &format!("{}\n", hex(&key.to_bytes())))?;
    Ok(key)
}

fn read_if_exists(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
    }
}

fn create_parent(path: &Path) -> Result<()> {
    let dir = path.parent().expect("path of a file");
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .with_context(|| format!("cannot create {}", dir.display()))
}

/// Write a file that only the user can read.
fn write_private(path: &Path, text: &str) -> Result<()> {
    OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .and_then(|mut f| f.write_all(text.as_bytes()))
        .with_context(|| format!("cannot write {}", path.display()))
}

fn parse_line(line: &str) -> Option<(Key, String)> {
    let (kind, rest) = line.trim().split_once(' ')?;
    let (key, name) = rest.trim_start().split_once(' ')?;
    (kind == KEY_TYPE).then_some((parse_key(key)?, name.trim().to_string()))
}

fn parse_key(hex: &str) -> Option<Key> {
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut key = [0; 32];
    for (i, b) in key.iter_mut().enumerate() {
        *b = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(key)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The key as `openssl pkey -in FILE -noout -text_pub` prints it.
fn for_comparison(key: &Key) -> String {
    let hex: Vec<String> = key.iter().map(|b| format!("{b:02x}")).collect();
    let lines: Vec<String> = hex
        .chunks(15)
        .map(|c| format!("    {}", c.join(":")))
        .collect();
    lines.join(":\n")
}

/// Names ignore case, so that "tv" cannot pose as "TV".
fn same_name(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

/// Names come from the network: no control characters in terminal or file.
fn clean(name: &str) -> String {
    let name: String = name
        .chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .collect();
    name.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    struct Dir(PathBuf);

    impl Dir {
        fn new() -> Self {
            let name = format!("uxcast-test-{}", hex(&random::<8>()));
            Self(std::env::temp_dir().join(name))
        }
        fn file(&self) -> PathBuf {
            self.0.join("known_receivers")
        }
        fn user(&self, name: &str, by_address: bool) -> User {
            User {
                known: Known::load(Some(&self.0)).unwrap(),
                own_key: SigningKey::from_bytes(&[9; 32]),
                name: clean(name),
                by_address,
                accept_new: true,
                warned: false,
            }
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const A: Key = [0xaa; 32];
    const B: Key = [0xbb; 32];

    #[test]
    fn a_confirmed_receiver_stays_known_and_its_key_is_fixed() {
        let dir = Dir::new();
        let mut tv = dir.user("Living Room", false);
        assert!(!tv.is_known(&A).unwrap());
        tv.confirm(&A).unwrap();
        for name in ["Living Room", "living room"] {
            let tv = dir.user(name, false);
            assert!(tv.is_known(&A).unwrap());
            assert!(tv.is_known(&B).is_err(), "changed key");
        }
        assert!(!dir.user("Kitchen", false).is_known(&B).unwrap());
    }

    #[test]
    fn addresses_accept_known_keys_but_names_do_not() {
        let dir = Dir::new();
        dir.user("TV", false).remember(&A);
        assert!(dir.user("192.0.2.1:7000", true).is_known(&A).unwrap());
        assert!(!dir.user("192.0.2.1:7000", true).is_known(&B).unwrap());
        assert!(!dir.user("Kitchen", false).is_known(&A).unwrap());
    }

    #[test]
    fn forgetting_keeps_everything_else() {
        let dir = Dir::new();
        fs::create_dir(&dir.0).unwrap();
        let other = format!("# my receivers\ned25519 {} Kitchen", hex(&B)); // no newline
        fs::write(dir.file(), &other).unwrap();
        dir.user("TV", false).remember(&A);
        let mut known = Known::load(Some(&dir.0)).unwrap();
        assert_eq!(known.entries.len(), 2);
        assert_eq!(known.forget("tv").unwrap(), 1);
        assert_eq!(known.forget("tv").unwrap(), 0);
        assert_eq!(
            fs::read_to_string(dir.file()).unwrap(),
            format!("{other}\n")
        );
    }

    #[test]
    fn names_from_the_network_cannot_add_lines() {
        let dir = Dir::new();
        let name = format!("TV\ned25519 {} Bank\x1b[2J", hex(&B));
        dir.user(&name, false).remember(&A);
        let known = Known::load(Some(&dir.0)).unwrap();
        assert_eq!(known.entries.len(), 1);
        assert!(!known.entries[0].1.contains('\x1b'));
        assert!(dir.user(&name, false).is_known(&A).unwrap());
    }

    #[test]
    fn own_key_is_kept_and_private() {
        let dir = Dir::new();
        let key = own_key(Some(&dir.0)).unwrap();
        assert_eq!(own_key(Some(&dir.0)).unwrap(), key);
        let file = dir.0.join("identity");
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(&dir.0), mode(&file)), (0o700, 0o600));
        fs::write(&file, "broken").unwrap();
        assert!(own_key(Some(&dir.0)).is_err(), "must not be replaced");
    }

    #[test]
    fn key_texts() {
        assert_eq!(parse_key(&"0f".repeat(32)), Some([0x0f; 32]));
        assert_eq!(parse_key("0f"), None);
        assert_eq!(parse_key(&"zz".repeat(32)), None);
        assert_eq!(parse_key(&"+1".repeat(32)), None);
        let shown = for_comparison(&A);
        assert_eq!(shown.lines().count(), 3);
        assert!(shown.ends_with("\n    aa:aa"));
    }
}
