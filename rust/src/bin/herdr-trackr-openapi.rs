use std::io::{self, Write};

fn main() -> anyhow::Result<()> {
    herdr_trackr::set_process_name()?;
    let mut stdout = io::BufWriter::new(io::stdout().lock());
    serde_json::to_writer_pretty(&mut stdout, &herdr_trackr::openapi::document())?;
    stdout.write_all(b"\n")?;
    stdout.flush()?;
    Ok(())
}
