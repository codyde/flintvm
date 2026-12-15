//! Build a flint 0.1-layout data directory for import tests on real HVF
//! (`tests/import-v01-mac.sh`): a stopped VM from DISK with a snapshot, the
//! kernel in `share/flint/`, and an imported image from IMAGE_DISK.
//!
//!     v01-store DIR DISK KERNEL IMAGE_DISK NAME

#[path = "../tests/support/v01.rs"]
mod v01;

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let [dir, disk, kernel, image, name] = a.as_slice() else {
        eprintln!("usage: v01-store DIR DISK KERNEL IMAGE_DISK NAME");
        std::process::exit(2);
    };
    std::fs::create_dir_all(dir).expect("create DIR");
    let s = v01::build(
        dir.as_ref(),
        disk.as_ref(),
        kernel.as_ref(),
        image.as_ref(),
        name,
    );
    println!("{} {} {}", s.vm_id, s.snap_id, s.image);
}
