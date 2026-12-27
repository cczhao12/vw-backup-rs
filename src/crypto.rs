//! 与 `openssl enc -aes-256-cbc -salt -pbkdf2 -iter 200000` 字节兼容的纯 Rust 加解密。
//!
//! 密文格式（OpenSSL "Salted__" 格式）：
//!   "Salted__" (8 字节) + salt (8 字节) + AES-256-CBC(PKCS#7) 密文
//! 密钥派生：PBKDF2-HMAC-SHA256(password, salt, 200000, 48 字节) → 前 32 字节为 key，后 16 字节为 IV。
//!
//! 流式处理，内存占用固定（不把整个文件读进内存）。

use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::Path;

use aes::cipher::{BlockDecryptMut, BlockEncryptMut, KeyIvInit};
use rand::RngCore;

type Aes256CbcEnc = cbc::Encryptor<aes::Aes256>;
type Aes256CbcDec = cbc::Decryptor<aes::Aes256>;
type Block = aes::Block;

const SALTED_MAGIC: &[u8; 8] = b"Salted__";
const SALT_LEN: usize = 8;
const KEY_LEN: usize = 32;
const IV_LEN: usize = 16;
const BLOCK_SIZE: usize = 16;
pub const PBKDF2_ITERS: u32 = 200_000;
const CHUNK: usize = 64 * 1024;

fn invalid_data(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.to_string())
}

/// PBKDF2-HMAC-SHA256 派生 key+iv。
fn derive_key_iv(pass: &str, salt: &[u8]) -> ([u8; KEY_LEN], [u8; IV_LEN]) {
    let mut dk = [0u8; KEY_LEN + IV_LEN];
    pbkdf2::pbkdf2_hmac::<sha2::Sha256>(pass.as_bytes(), salt, PBKDF2_ITERS, &mut dk);
    let mut key = [0u8; KEY_LEN];
    let mut iv = [0u8; IV_LEN];
    key.copy_from_slice(&dk[..KEY_LEN]);
    iv.copy_from_slice(&dk[KEY_LEN..]);
    (key, iv)
}

fn encrypt_block(enc: &mut Aes256CbcEnc, chunk: &[u8], w: &mut impl Write) -> io::Result<()> {
    debug_assert_eq!(chunk.len(), BLOCK_SIZE);
    let mut b = *Block::from_slice(chunk);
    enc.encrypt_block_mut(&mut b);
    w.write_all(&b)
}

/// 把 reader 的全部内容加密写入 writer。
pub fn encrypt_reader<R: Read, W: Write>(mut r: R, mut w: W, pass: &str) -> io::Result<()> {
    let mut salt = [0u8; SALT_LEN];
    rand::rngs::OsRng.fill_bytes(&mut salt);
    let (key, iv) = derive_key_iv(pass, &salt);
    let mut enc =
        Aes256CbcEnc::new_from_slices(&key, &iv).map_err(|_| invalid_data("key/iv 长度错误"))?;

    w.write_all(SALTED_MAGIC)?;
    w.write_all(&salt)?;

    let mut buf = vec![0u8; CHUNK];
    let mut pending: Vec<u8> = Vec::with_capacity(CHUNK + BLOCK_SIZE);
    loop {
        let n = r.read(&mut buf)?;
        if n == 0 {
            break;
        }
        pending.extend_from_slice(&buf[..n]);
        let full = pending.len() / BLOCK_SIZE * BLOCK_SIZE;
        for chunk in pending[..full].chunks_exact(BLOCK_SIZE) {
            encrypt_block(&mut enc, chunk, &mut w)?;
        }
        pending.drain(..full);
    }
    // PKCS#7 填充：补 1..=16 字节
    let pad = BLOCK_SIZE - pending.len();
    pending.resize(pending.len() + pad, pad as u8);
    for chunk in pending.chunks_exact(BLOCK_SIZE) {
        encrypt_block(&mut enc, chunk, &mut w)?;
    }
    w.flush()
}

/// 解密 reader 的 OpenSSL 格式密文写入 writer；密码错误或密文损坏返回 InvalidData。
pub fn decrypt_reader<R: Read, W: Write>(mut r: R, mut w: W, pass: &str) -> io::Result<()> {
    let mut head = [0u8; SALTED_MAGIC.len() + SALT_LEN];
    r.read_exact(&mut head)
        .map_err(|_| invalid_data("密文过短或不是 OpenSSL 加密格式"))?;
    if &head[..SALTED_MAGIC.len()] != SALTED_MAGIC {
        return Err(invalid_data("密文缺少 Salted__ 头"));
    }
    let salt = &head[SALTED_MAGIC.len()..];
    let (key, iv) = derive_key_iv(pass, salt);
    let mut dec =
        Aes256CbcDec::new_from_slices(&key, &iv).map_err(|_| invalid_data("key/iv 长度错误"))?;

    let mut buf = vec![0u8; CHUNK];
    let mut carry: Vec<u8> = Vec::with_capacity(CHUNK + BLOCK_SIZE);
    let mut pending_plain: Option<Block> = None;

    loop {
        let n = r.read(&mut buf)?;
        if n == 0 {
            break;
        }
        carry.extend_from_slice(&buf[..n]);
        let full = carry.len() / BLOCK_SIZE * BLOCK_SIZE;
        for chunk in carry[..full].chunks_exact(BLOCK_SIZE) {
            let mut b = *Block::from_slice(chunk);
            dec.decrypt_block_mut(&mut b);
            // 始终扣留最后一个明文块，等读到 EOF 再校验并去掉填充
            if let Some(prev) = pending_plain.replace(b) {
                w.write_all(&prev)?;
            }
        }
        carry.drain(..full);
    }
    if !carry.is_empty() {
        return Err(invalid_data("密文长度不是 16 字节的整数倍"));
    }
    let last = pending_plain.ok_or_else(|| invalid_data("密文为空"))?;
    let pad = last[BLOCK_SIZE - 1] as usize;
    if pad == 0 || pad > BLOCK_SIZE || !last[BLOCK_SIZE - pad..].iter().all(|&x| x == pad as u8) {
        return Err(invalid_data("密码错误或密文已损坏"));
    }
    w.write_all(&last[..BLOCK_SIZE - pad])?;
    w.flush()
}

/// 加密文件：in_file → out_file。失败时清理半成品输出文件。
pub fn encrypt_file(in_file: &Path, out_file: &Path, pass: &str) -> io::Result<()> {
    let r = BufReader::new(File::open(in_file)?);
    let w = BufWriter::new(File::create(out_file)?);
    let res = encrypt_reader(r, w, pass);
    if res.is_err() {
        let _ = fs::remove_file(out_file);
    }
    res
}

/// 解密文件：in_file → out_file。失败时清理半成品输出文件。
pub fn decrypt_file(in_file: &Path, out_file: &Path, pass: &str) -> io::Result<()> {
    let r = BufReader::new(File::open(in_file)?);
    let w = BufWriter::new(File::create(out_file)?);
    let res = decrypt_reader(r, w, pass);
    if res.is_err() {
        let _ = fs::remove_file(out_file);
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn enc_to_vec(data: &[u8], pass: &str) -> Vec<u8> {
        let mut out = Vec::new();
        encrypt_reader(data, &mut out, pass).unwrap();
        out
    }

    fn dec_from_slice(data: &[u8], pass: &str) -> io::Result<Vec<u8>> {
        let mut out = Vec::new();
        decrypt_reader(data, &mut out, pass)?;
        Ok(out)
    }

    #[test]
    fn pbkdf2_hmac_sha256_known_vector() {
        // 标准测试向量（RFC 7914 §11 同源）：P="password", S="salt", c=1, dkLen=32
        let mut dk = [0u8; 32];
        pbkdf2::pbkdf2_hmac::<sha2::Sha256>(b"password", b"salt", 1, &mut dk);
        let hex: String = dk.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            hex,
            "120fb6cffcf8b32c43e7225256c4f837a86548c92ccc35480805987cb70be17b"
        );
    }

    #[test]
    fn header_layout_is_salted_magic_plus_salt() {
        let c = enc_to_vec(b"hello", "test-pass-123");
        assert_eq!(&c[..8], b"Salted__");
        // 8 magic + 8 salt + 至少 1 个填充块
        assert_eq!((c.len() - 16) % 16, 0);
        assert_eq!(c.len(), 16 + 16);
        // 同一明文两次加密使用不同 salt
        let c2 = enc_to_vec(b"hello", "test-pass-123");
        assert_ne!(c[8..16], c2[8..16]);
    }

    /// 各种长度（跨块边界、空输入、非对齐输入）往返一致。
    #[test]
    fn roundtrip_lengths() {
        let pass = "test-pass-123";
        for len in [0usize, 1, 15, 16, 17, 65_535, 65_537, 200_000] {
            let data: Vec<u8> = (0..len).map(|i| (i * 31 + 7) as u8).collect();
            let enc = enc_to_vec(&data, pass);
            // 8 字节 magic + 8 字节 salt + 至少一个填充块，密文部分必为 16 的整数倍
            assert!(enc.len() >= 32 && (enc.len() - 16) % 16 == 0, "len={len}");
            let dec = dec_from_slice(&enc, pass).unwrap();
            assert_eq!(dec, data, "len={len}");
        }
    }

    #[test]
    fn padding_is_pkcs7_and_wrong_password_rejected() {
        // 空明文：填充 16 个 0x10
        let enc = enc_to_vec(b"", "pass-12345678");
        assert_eq!(enc.len(), 16 + 16);
        assert!(dec_from_slice(&enc, "wrong-pass").is_err());
        // 篡改最后一个字节 → 填充校验必失败
        let mut bad = enc.clone();
        let n = bad.len();
        bad[n - 1] ^= 0x01;
        assert!(dec_from_slice(&bad, "pass-12345678").is_err());
        // 截断到非 16 倍数 → 失败
        let mut trunc = enc.clone();
        trunc.pop();
        assert!(dec_from_slice(&trunc, "pass-12345678").is_err());
        // 头部错误 → 失败
        assert!(dec_from_slice(b"not-encrypted-data", "pass-12345678").is_err());
    }

    #[test]
    fn tampered_ciphertext_breaks_padding() {
        let data = vec![7u8; 100];
        let mut enc = enc_to_vec(&data, "test-pass-123");
        let n = enc.len();
        enc[n - 20] ^= 0xff; // 改倒数第二个块 → 最后一个明文块随机化，填充几乎必然非法
        assert!(dec_from_slice(&enc, "test-pass-123").is_err());
    }

    fn find_openssl() -> Option<String> {
        for cand in ["openssl", r"D:\agent\devenv\tools\git\usr\bin\openssl.exe"] {
            if Command::new(cand)
                .arg("version")
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
            {
                return Some(cand.to_string());
            }
        }
        None
    }

    /// 与系统 openssl 双向互操作（本机无 openssl 时跳过）。
    #[test]
    fn compatible_with_system_openssl_both_ways() {
        let Some(openssl) = find_openssl() else {
            eprintln!("跳过：未找到 openssl 可执行文件");
            return;
        };
        let tmp = tempfile::tempdir().unwrap();
        let pass = "cross-compat-pass-密码";
        let plaintext: Vec<u8> = (0..150_000usize)
            .map(|i| (i * 13 + i / 251) as u8)
            .collect();
        let plain_path = tmp.path().join("plain.tar.gz");
        std::fs::write(&plain_path, &plaintext).unwrap();

        // 1) Rust 加密 → openssl 解密
        let rust_enc = tmp.path().join("rust.enc");
        encrypt_file(&plain_path, &rust_enc, pass).unwrap();
        let dec_by_ossl = tmp.path().join("ossl_dec.bin");
        let out = Command::new(&openssl)
            .args([
                "enc",
                "-d",
                "-aes-256-cbc",
                "-pbkdf2",
                "-iter",
                "200000",
                "-pass",
            ])
            .arg(format!("pass:{pass}"))
            .arg("-in")
            .arg(&rust_enc)
            .arg("-out")
            .arg(&dec_by_ossl)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "openssl 解密 Rust 密文失败: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(std::fs::read(&dec_by_ossl).unwrap(), plaintext);

        // 2) openssl 加密 → Rust 解密
        let ossl_enc = tmp.path().join("ossl.enc");
        let out = Command::new(&openssl)
            .args([
                "enc",
                "-aes-256-cbc",
                "-salt",
                "-pbkdf2",
                "-iter",
                "200000",
                "-pass",
            ])
            .arg(format!("pass:{pass}"))
            .arg("-in")
            .arg(&plain_path)
            .arg("-out")
            .arg(&ossl_enc)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "openssl 加密失败: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let dec_by_rust = tmp.path().join("rust_dec.bin");
        decrypt_file(&ossl_enc, &dec_by_rust, pass).unwrap();
        assert_eq!(std::fs::read(&dec_by_rust).unwrap(), plaintext);

        // 3) 错误口令
        assert!(decrypt_file(&ossl_enc, &tmp.path().join("bad.bin"), "wrong-password").is_err());
    }
}
