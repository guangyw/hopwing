use sha2::{Digest, Sha256};
use std::{fs, path::Path};

fn hash_path(path: &Path, hash: &mut Sha256) {
    if path.is_dir() {
        let mut files: Vec<_> = fs::read_dir(path)
            .unwrap()
            .map(|p| p.unwrap().path())
            .collect();
        files.sort();
        for file in files {
            hash_path(&file, hash);
        }
    } else {
        hash.update(path.as_os_str().as_encoded_bytes());
        hash.update([0]);
        hash.update(fs::read(path).unwrap());
        hash.update([0]);
    }
}

fn main() {
    let mut hash = Sha256::new();
    for name in ["rust", "Cargo.toml", "Cargo.lock", "build.rs"] {
        println!("cargo:rerun-if-changed={name}");
        hash_path(Path::new(name), &mut hash);
    }
    println!(
        "cargo:rustc-env=HOPWING_BUILD_ID={:.16}",
        format!("{:x}", hash.finalize())
    );
}
