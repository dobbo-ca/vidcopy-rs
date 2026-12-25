//! Times one copy: `bench SOURCE OUT THREADS`. Bench branch only.
use std::fs::File;
use std::io::{BufReader, Write};
use std::sync::atomic::AtomicBool;
use std::time::Instant;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let a: Vec<String> = std::env::args().collect();
    let [_, source, out, threads] = a.as_slice() else {
        return Err("bench SOURCE OUT THREADS".into());
    };
    let src = BufReader::new(File::open(source)?);
    let limits = vidcopy::Limits {
        max_threads: threads.parse()?,
        ..Default::default()
    };
    let mut body = Vec::new();
    let cancel = AtomicBool::new(false);
    let t = Instant::now();
    let c = vidcopy::encode_av1_unchecked(src, &mut body, &Default::default(), &limits, &cancel)?;
    println!("wall_s={:.2} bytes={}", t.elapsed().as_secs_f64(), c.bytes);
    let mut f = File::create(out)?;
    f.write_all(&c.head)?;
    f.write_all(&body)?;
    Ok(())
}
