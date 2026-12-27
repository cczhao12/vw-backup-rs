//! tar.gz 打包与解包（对应原版 tarGzDir / extractTarGz）。

use std::fs::{self, File};
use std::io;
use std::path::Path;

use flate2::write::GzEncoder;
use flate2::Compression;

/// 把 src_dir 下的全部内容打成 tar.gz。
///
/// 若 out_file 位于 src_dir 内，会跳过它自身：否则会一边写 tar 一边把它当输入读，
/// 头部 size 与实际内容不符（原版修复过的 `archive/tar: write too long` 问题）。
pub fn tar_gz_dir(src_dir: &Path, out_file: &Path) -> io::Result<()> {
    let f = File::create(out_file)?;
    // 必须在创建之后取规范路径（创建前文件不存在，canonicalize 会失败）
    let skip = fs::canonicalize(out_file).ok();
    let gz = GzEncoder::new(f, Compression::default());
    let mut builder = tar::Builder::new(gz);
    builder.follow_symlinks(false);
    append_dir_recursive(&mut builder, src_dir, src_dir, skip.as_deref())?;
    let gz = builder.into_inner()?;
    gz.finish()?;
    Ok(())
}

fn append_dir_recursive<W: io::Write>(
    b: &mut tar::Builder<W>,
    root: &Path,
    dir: &Path,
    skip: Option<&Path>,
) -> io::Result<()> {
    let mut entries: Vec<fs::DirEntry> = fs::read_dir(dir)?.collect::<Result<Vec<_>, _>>()?;
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let path = e.path();
        if let Some(skip) = skip {
            if fs::canonicalize(&path).ok().as_deref() == Some(skip) {
                continue;
            }
        }
        let ft = e.file_type()?;
        let rel = path.strip_prefix(root).unwrap_or(&path);
        let name = rel
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/");
        if ft.is_dir() {
            b.append_dir(&name, &path)?;
            append_dir_recursive(b, root, &path, skip)?;
        } else {
            b.append_path_with_name(&path, &name)?;
        }
    }
    Ok(())
}

/// 把 tar.gz 解包到 dst；拒绝包含 `..` 的路径。只看普通文件与目录（符号链接等跳过）。
pub fn extract_tar_gz(tar_file: &Path, dst: &Path) -> Result<(), String> {
    let f = File::open(tar_file).map_err(|e| e.to_string())?;
    let gz = flate2::read::GzDecoder::new(f);
    let mut ar = tar::Archive::new(gz);
    let entries = ar.entries().map_err(|e| e.to_string())?;
    for entry in entries {
        let mut entry = entry.map_err(|e| e.to_string())?;
        let name = String::from_utf8_lossy(&entry.path_bytes()).into_owned();
        if name.contains("..") {
            return Err(format!("非法的压缩包路径: {name}"));
        }
        let p = dst.join(&name);
        let et = entry.header().entry_type();
        if et.is_dir() {
            crate::util::create_dir_0700(&p).map_err(|e| e.to_string())?;
            continue;
        }
        if !et.is_file() {
            continue;
        }
        if let Some(parent) = p.parent() {
            crate::util::create_dir_0700(parent).map_err(|e| e.to_string())?;
        }
        let mut nf = File::create(&p).map_err(|e| e.to_string())?;
        io::copy(&mut entry, &mut nf).map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_nested_dirs_and_binary_files() {
        let work = tempfile::tempdir().unwrap();
        let src = work.path().join("src");
        fs::create_dir_all(src.join("attachments/sub")).unwrap();
        fs::write(src.join("db.sqlite3"), vec![0u8; 70_000]).unwrap();
        fs::write(src.join("config.json"), r#"{"a":1}"#).unwrap();
        fs::write(src.join("attachments/a.bin"), b"attach-a").unwrap();
        fs::write(src.join("attachments/sub/b.bin"), b"attach-b").unwrap();
        fs::create_dir_all(src.join("sends")).unwrap();

        let out = work.path().join("payload.tar.gz");
        tar_gz_dir(&src, &out).unwrap();

        let dst = work.path().join("dst");
        fs::create_dir_all(&dst).unwrap();
        extract_tar_gz(&out, &dst).unwrap();
        assert_eq!(fs::read(dst.join("db.sqlite3")).unwrap(), vec![0u8; 70_000]);
        assert_eq!(fs::read(dst.join("config.json")).unwrap(), br#"{"a":1}"#);
        assert_eq!(
            fs::read(dst.join("attachments/a.bin")).unwrap(),
            b"attach-a"
        );
        assert_eq!(
            fs::read(dst.join("attachments/sub/b.bin")).unwrap(),
            b"attach-b"
        );
        assert!(dst.join("attachments").is_dir());
        assert!(dst.join("sends").is_dir());
    }

    /// 回归：输出文件位于被打包目录内时必须跳过自身，不能出现 write too long。
    #[test]
    fn skips_output_file_inside_src_dir() {
        let work = tempfile::tempdir().unwrap();
        let big = vec![b'k'; 64 * 1024];
        for n in ["a.bin", "db.sqlite3", "z.bin"] {
            fs::write(work.path().join(n), &big).unwrap();
        }
        let out = work.path().join("payload.tar.gz");
        tar_gz_dir(work.path(), &out).unwrap();

        let dst = work.path().join("out");
        fs::create_dir_all(&dst).unwrap();
        extract_tar_gz(&out, &dst).unwrap();
        assert!(
            !dst.join("payload.tar.gz").exists(),
            "输出文件不应被打进 tar 包"
        );
        for n in ["a.bin", "db.sqlite3", "z.bin"] {
            assert_eq!(
                fs::read(dst.join(n)).unwrap().len(),
                big.len(),
                "文件 {n} 内容长度异常"
            );
        }
    }

    #[test]
    fn extract_rejects_path_traversal() {
        // 手工构造一个含 ../evil 条目的 tar.gz
        let work = tempfile::tempdir().unwrap();
        let tar_path = work.path().join("evil.tar.gz");
        {
            let f = File::create(&tar_path).unwrap();
            let gz = GzEncoder::new(f, Compression::default());
            let mut b = tar::Builder::new(gz);
            let data = b"evil";
            let mut hdr = tar::Header::new_gnu();
            hdr.set_size(data.len() as u64);
            hdr.set_mode(0o644);
            hdr.set_entry_type(tar::EntryType::Regular);
            // 直接写名字字节，绕过 Header::set_path 的校验
            let name = b"../evil.txt";
            let gnu_name = &mut hdr.as_gnu_mut().unwrap().name;
            gnu_name[..name.len()].copy_from_slice(name);
            hdr.set_cksum();
            b.append(&hdr, &data[..]).unwrap();
            b.into_inner().unwrap().finish().unwrap();
        }
        let dst = work.path().join("dst");
        fs::create_dir_all(&dst).unwrap();
        let err = extract_tar_gz(&tar_path, &dst).unwrap_err();
        assert!(err.contains("非法的压缩包路径"), "err={err}");
        assert!(!work.path().join("evil.txt").exists());
    }

    #[test]
    fn roundtrip_empty_dir() {
        let work = tempfile::tempdir().unwrap();
        let src = work.path().join("empty");
        fs::create_dir_all(&src).unwrap();
        let out = work.path().join("empty.tar.gz");
        tar_gz_dir(&src, &out).unwrap();
        let dst = work.path().join("dst");
        fs::create_dir_all(&dst).unwrap();
        extract_tar_gz(&out, &dst).unwrap();
        assert_eq!(fs::read_dir(&dst).unwrap().count(), 0);
    }
}
