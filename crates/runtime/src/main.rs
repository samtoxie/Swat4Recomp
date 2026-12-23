//! swat4 <image dir> <build dir> [guest args...]
//!
//! Maps the original images, attaches the recompiled code and runs the first
//! module in the manifest (the executable).
mod bink;
mod d3d9;
mod guest;
mod helpers;
mod input;
mod loader;
mod openal;
mod os;
#[cfg(unix)]
mod prof;
mod sdl;
mod seh;
mod win32;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() < 2 {
        eprintln!("usage: swat4 <image dir> <build dir> [args...]");
        std::process::exit(2);
    }
    os::watch_stop();
    // Lifted frames nest on the host stack, so give the main guest thread a large one.
    let t = std::thread::Builder::new().stack_size(256 << 20).spawn(move || {
        if let Err(e) = loader::boot(args[0].as_ref(), args[1].as_ref(), &args[2..]) {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
    });
    t.expect("spawn main guest thread").join().expect("main guest thread panicked");
}
