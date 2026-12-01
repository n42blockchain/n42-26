//! `n42-keygen`: writes the key files an n42-26 validator reads through
//! `N42_VALIDATOR_KEY=@<file>` and `N42_P2P_KEY=@<file>`, and prints the
//! public values an operator posts (BLS public key, libp2p peer id).
//!
//! The secret is never printed. A new file is created with mode 0600 and
//! `create_new`, so an existing file is never overwritten.

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::ExitCode,
};

use n42_primitives::BlsSecretKey;

const USAGE: &str = "usage:
  n42-keygen bls --out <file>      write a new BLS secret key (hex), print its public key
  n42-keygen p2p --out <file>      write a new libp2p ed25519 node key (hex), print its peer id
  n42-keygen bls-pubkey <file>     print the BLS public key of an existing key file
  n42-keygen p2p-id <file>         print the peer id of an existing node key file

Files are written with mode 0600 and never overwritten. The secret is never printed.";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(lines) => {
            for line in lines {
                println!("{line}");
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("n42-keygen: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: &[String]) -> Result<Vec<String>, String> {
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    match words.as_slice() {
        ["bls", "--out", path] => {
            let path = PathBuf::from(path);
            let (secret, public) = new_bls_key()?;
            write_private_new(&path, &format!("{}\n", hex::encode(secret)))?;
            Ok(vec![
                format!("blsKey 0x{}", hex::encode(public)),
                format!("file {}", path.display()),
            ])
        }
        ["p2p", "--out", path] => {
            let path = PathBuf::from(path);
            let secret = random_bytes()?;
            let peer_id = p2p_peer_id(secret)?;
            write_private_new(&path, &format!("{}\n", hex::encode(secret)))?;
            Ok(vec![
                format!("peerId {peer_id}"),
                format!("file {}", path.display()),
            ])
        }
        ["bls-pubkey", path] => {
            let secret = read_private_hex32(Path::new(path))?;
            Ok(vec![format!(
                "blsKey 0x{}",
                hex::encode(bls_public_key(&secret)?)
            )])
        }
        ["p2p-id", path] => {
            let secret = read_private_hex32(Path::new(path))?;
            Ok(vec![format!("peerId {}", p2p_peer_id(secret)?)])
        }
        _ => Err(USAGE.to_string()),
    }
}

fn random_bytes() -> Result<[u8; 32], String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|error| format!("no OS randomness: {error}"))?;
    Ok(bytes)
}

/// A uniform secret in `[1, r)`: 32 random bytes are drawn again until the
/// node's own parser (`BlsSecretKey::from_bytes`, big-endian, rejects zero
/// and values >= the BLS12-381 group order r) accepts them. About 45% of
/// draws are accepted, so the loop ends quickly.
fn new_bls_key() -> Result<([u8; 32], [u8; 48]), String> {
    loop {
        let bytes = random_bytes()?;
        if let Ok(secret) = BlsSecretKey::from_bytes(&bytes) {
            return Ok((bytes, secret.public_key().to_bytes()));
        }
    }
}

fn bls_public_key(secret: &[u8; 32]) -> Result<[u8; 48], String> {
    BlsSecretKey::from_bytes(secret)
        .map(|secret| secret.public_key().to_bytes())
        .map_err(|_| "not a valid BLS secret key (zero or not below the group order)".to_string())
}

/// The peer id the node derives from `N42_P2P_KEY` (an ed25519 secret).
fn p2p_peer_id(mut secret: [u8; 32]) -> Result<String, String> {
    let secret = libp2p::identity::ed25519::SecretKey::try_from_bytes(&mut secret)
        .map_err(|error| format!("not a valid ed25519 secret: {error}"))?;
    let keypair = libp2p::identity::Keypair::from(libp2p::identity::ed25519::Keypair::from(secret));
    Ok(keypair.public().to_peer_id().to_string())
}

fn write_private_new(path: &Path, text: &str) -> Result<(), String> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::AlreadyExists {
            format!("{} already exists; not overwritten", path.display())
        } else {
            format!("cannot create {}: {error}", path.display())
        }
    })?;
    file.write_all(text.as_bytes())
        .and_then(|()| file.sync_all())
        .map_err(|error| format!("cannot write {}: {error}", path.display()))
}

/// Reads a 32-byte hex key from a file that group and others cannot access,
/// as the node requires.
fn read_private_hex32(path: &Path) -> Result<[u8; 32], String> {
    let metadata =
        fs::metadata(path).map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = metadata.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            return Err(format!(
                "{} has mode {mode:o}; group and others must have no access (chmod 600)",
                path.display()
            ));
        }
    }
    let text = fs::read_to_string(path)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    let text = text.trim();
    let text = text.strip_prefix("0x").unwrap_or(text);
    let bytes = hex::decode(text).map_err(|_| format!("{} is not hex", path.display()))?;
    bytes
        .try_into()
        .map_err(|bytes: Vec<u8>| format!("{} holds {} bytes, not 32", path.display(), bytes.len()))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// The BLS12-381 group order r, big-endian.
    const R: [u8; 32] = [
        0x73, 0xed, 0xa7, 0x53, 0x29, 0x9d, 0x7d, 0x48, 0x33, 0x39, 0xd8, 0x08, 0x09, 0xa1, 0xd8,
        0x05, 0x53, 0xbd, 0xa4, 0x02, 0xff, 0xfe, 0x5b, 0xfe, 0xff, 0xff, 0xff, 0xff, 0x00, 0x00,
        0x00, 0x01,
    ];

    fn args(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| word.to_string()).collect()
    }

    #[test]
    fn bls_secrets_are_nonzero_and_below_the_group_order() {
        for _ in 0..2000 {
            let (secret, _) = new_bls_key().unwrap();
            assert!(secret < R && secret != [0u8; 32]);
        }
    }

    #[test]
    fn the_parser_rejects_the_group_order_and_above() {
        assert!(BlsSecretKey::from_bytes(&R).is_err());
        assert!(BlsSecretKey::from_bytes(&[0xff; 32]).is_err());
        let mut below = R;
        below[31] = 0;
        assert!(BlsSecretKey::from_bytes(&below).is_ok());
    }

    #[test]
    fn bls_writes_a_private_file_and_prints_only_the_public_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bls.hex");
        let out = run(&args(&["bls", "--out", path.to_str().unwrap()])).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let secret: [u8; 32] = hex::decode(text.trim()).unwrap().try_into().unwrap();
        assert!(secret < R);
        assert_eq!(
            out[0],
            format!("blsKey 0x{}", hex::encode(bls_public_key(&secret).unwrap()))
        );
        assert!(!out.join("\n").contains(text.trim()));
        // The public key read back from the file matches.
        assert_eq!(
            run(&args(&["bls-pubkey", path.to_str().unwrap()])).unwrap()[0],
            out[0]
        );
    }

    #[test]
    fn an_existing_file_is_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        for kind in ["bls", "p2p"] {
            let path = dir.path().join(format!("{kind}.hex"));
            fs::write(&path, "keep\n").unwrap();
            let error = run(&args(&[kind, "--out", path.to_str().unwrap()])).unwrap_err();
            assert!(error.contains("already exists"), "{error}");
            assert_eq!(fs::read_to_string(&path).unwrap(), "keep\n");
        }
    }

    #[test]
    fn p2p_prints_the_peer_id_the_node_derives() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p2p.hex");
        let out = run(&args(&["p2p", "--out", path.to_str().unwrap()])).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(out[0].starts_with("peerId 12D3KooW"), "{}", out[0]);
        assert_eq!(
            run(&args(&["p2p-id", path.to_str().unwrap()])).unwrap()[0],
            out[0]
        );
    }

    #[test]
    fn known_vectors() {
        // mxv131 member 3: the genesis blsKey and the peer id it ran with.
        let dir = tempfile::tempdir().unwrap();
        let bls = dir.path().join("bls.hex");
        write_private_new(
            &bls,
            "009185a11745690ccacc5c0b6956768b03895bc523ccca8e22c843d0b1149d14\n",
        )
        .unwrap();
        assert_eq!(
            run(&args(&["bls-pubkey", bls.to_str().unwrap()])).unwrap()[0],
            "blsKey 0x894f06c3710d20c22b0c039a0aae3d64139ee6485b5effd3b9dd0f7f8a3609e390d5fc95b4a1e6302e6b986f5b126318"
        );
        let p2p = dir.path().join("p2p.hex");
        write_private_new(&p2p, &format!("{}\n", "e5".repeat(32))).unwrap();
        assert_eq!(
            run(&args(&["p2p-id", p2p.to_str().unwrap()])).unwrap()[0],
            "peerId 12D3KooWF6JuH3LLjYTBfXx6J5M95zDWewcAE3miBa5T5hWq5GP6"
        );
    }

    #[test]
    fn a_key_file_open_to_others_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p2p.hex");
        fs::write(&path, format!("{}\n", "e5".repeat(32))).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        let error = run(&args(&["p2p-id", path.to_str().unwrap()])).unwrap_err();
        assert!(error.contains("chmod 600"), "{error}");
    }
}
