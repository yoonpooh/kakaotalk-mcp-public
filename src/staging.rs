use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::Path;

use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;

const MAX_BYTES: usize = 7 * 1024 * 1024;

pub fn stage_attachment(args: &Value) -> Result<Value> {
    let home = std::env::var_os("HOME").context("No home directory")?;
    stage(
        args,
        &Path::new(&home).join(".codex/plugins/data/kakaotalk/staged"),
    )
}

fn stage(args: &Value, directory: &Path) -> Result<Value> {
    let fields = args.as_object().context("Invalid attachment")?;
    ensure!(fields.len() == 3, "Invalid attachment fields");
    let name = args["filename"].as_str().context("Missing filename")?;
    ensure!(
        !matches!(name, "" | "." | "..")
            && name.encode_utf16().count() <= 160
            && !name.bytes().any(|c| c < 32 || c == b'/' || c == b'\\'),
        "Invalid filename"
    );
    let encoded = args["content_base64"].as_str().context("Missing data")?;
    ensure!(
        !encoded.is_empty() && encoded.len().is_multiple_of(4),
        "Invalid base64"
    );
    let pad = if encoded.ends_with("==") {
        2
    } else {
        usize::from(encoded.ends_with('='))
    };
    let size = encoded.len() / 4 * 3 - pad;
    ensure!(
        size <= MAX_BYTES,
        "Attachment exceeds the 7 MiB staging limit."
    );
    let digest = args["sha256"].as_str().context("Missing checksum")?;
    ensure!(
        digest.len() == 64
            && digest
                .bytes()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
        "Invalid checksum"
    );
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 48 * 1024];
    let chunks = encoded.as_bytes().chunks(64 * 1024);
    let mut decoded = 0;
    for part in chunks.clone() {
        let n = STANDARD.decode_slice(part, &mut buffer)?;
        decoded += n;
        hasher.update(&buffer[..n]);
    }
    ensure!(
        decoded == size && crate::hex(&hasher.finalize()) == digest,
        "Checksum mismatch"
    );
    let root = directory.join(digest);
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&root)?;
    ensure!(
        root.symlink_metadata()?.is_dir(),
        "Unsafe staging directory"
    );
    let root = root.canonicalize()?;
    let path = root.join(name);
    let mut file = NamedTempFile::new_in(&root)?;
    for part in chunks {
        let n = STANDARD.decode_slice(part, &mut buffer)?;
        file.write_all(&buffer[..n])?;
    }
    file.as_file().sync_all()?;
    if let Err(err) = fs::hard_link(file.path(), &path) {
        if err.kind() != io::ErrorKind::AlreadyExists {
            return Err(err.into());
        }
        let current = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)?;
        let stat = current.metadata()?;
        ensure!(
            stat.is_file() && stat.len() == size as u64,
            "Existing file differs"
        );
        let mut hash = Sha256::new();
        let mut reader = current.take(size as u64 + 1);
        loop {
            let n = reader.read(&mut buffer)?;
            if n == 0 {
                break;
            }
            hash.update(&buffer[..n]);
        }
        ensure!(
            crate::hex(&hash.finalize()) == digest,
            "Existing file differs"
        );
    }
    Ok(json!({"path":path,"filename":name,"bytes":size,"sha256":digest,"sent":false}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};
    fn input(data: &[u8]) -> Value {
        json!({"filename":"파일.txt","content_base64":STANDARD.encode(data),"sha256":crate::hex(&Sha256::digest(data))})
    }
    #[test]
    fn private_atomic_and_idempotent() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let data = vec![17; MAX_BYTES];
        let args = input(&data);
        let result = stage(&args, tmp.path())?;
        let file = Path::new(result["path"].as_str().unwrap());
        assert_eq!(fs::read(file)?, data);
        assert_eq!(file.metadata()?.permissions().mode() & 0o777, 0o600);
        assert_eq!(result, stage(&args, tmp.path())?);
        fs::write(file, b"replaced")?;
        assert!(stage(&args, tmp.path()).is_err());
        assert_eq!(fs::read(file)?, b"replaced");
        fs::remove_file(file)?;
        symlink(tmp.path().join("target"), file)?;
        assert!(stage(&args, tmp.path()).is_err());
        assert!(!tmp.path().join("target").exists());
        Ok(())
    }
    #[test]
    fn reject_invalid_data_before_writing() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut args = input(b"a");
        for name in ["..", "../bad", "/tmp/bad", "", "a\\b"] {
            args["filename"] = json!(name);
            assert!(stage(&args, tmp.path()).is_err());
        }
        let mut args = input(b"a");
        for data in ["", "YR==", "Zg==", "YQ==YQ=="] {
            args["content_base64"] = json!(data);
            assert!(stage(&args, tmp.path()).is_err());
        }
        assert!(stage(&input(&vec![3; MAX_BYTES + 1]), tmp.path()).is_err());
        let mut split = input(&vec![0; 48 * 1024]);
        split["content_base64"] = json!(format!("{}AA==", STANDARD.encode(vec![0; 48 * 1024 - 1])));
        assert!(stage(&split, tmp.path()).is_err());
        assert_eq!(tmp.path().read_dir()?.count(), 0);
        Ok(())
    }
}
