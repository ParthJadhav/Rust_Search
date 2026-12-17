//! Run with cargo run --example search -- . rs 10
use rust_search::Search;
use std::{
    env,
    io::{self, Write},
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args_os().skip(1);
    let usage = "usage: search <root> <extension> [limit]";
    let root = args.next().ok_or(usage)?;
    let extension = args
        .next()
        .ok_or(usage)?
        .into_string()
        .map_err(|_| "extension must be UTF-8")?;
    let mut builder = Search::in_dir(root).extensions([extension]).threads(0);
    if let Some(limit) = args.next() {
        builder = builder.limit(limit.to_str().ok_or(usage)?.parse()?);
    }
    if args.next().is_some() {
        return Err(usage.into());
    }
    let mut out = io::BufWriter::new(io::stdout().lock());
    for hit in builder.walk()? {
        writeln!(out, "{}", hit?.path().display())?;
    }
    out.flush()?;
    Ok(())
}
