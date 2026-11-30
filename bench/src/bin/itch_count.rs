//! Pass 1 of the NASDAQ ITCH 5.0 trial: count messages by type and validate framing.
//!
//! The NASDAQ sample files frame every message with a 2-byte big-endian length.
//! Usage: zcat data/01302019.NASDAQ_ITCH50.gz | itch_count

use std::io::{self, BufReader, ErrorKind, Read};
use std::time::Instant;

/// Fixed message sizes from the ITCH 5.0 spec (excluding the 2-byte frame length).
fn expected_len(t: u8) -> Option<u16> {
    Some(match t {
        b'S' => 12,
        b'R' => 39,
        b'H' => 25,
        b'Y' => 20,
        b'L' => 26,
        b'V' => 35,
        b'W' => 12,
        b'K' => 28,
        b'J' => 35,
        b'h' => 21,
        b'A' => 36,
        b'F' => 40,
        b'E' => 31,
        b'C' => 36,
        b'X' => 23,
        b'D' => 19,
        b'U' => 35,
        b'P' => 44,
        b'Q' => 40,
        b'B' => 19,
        b'I' => 50,
        b'N' => 20,
        _ => return None,
    })
}

fn name(t: u8) -> &'static str {
    match t {
        b'S' => "System event",
        b'R' => "Stock directory",
        b'H' => "Trading action",
        b'Y' => "Reg SHO restriction",
        b'L' => "Market participant position",
        b'V' => "MWCB decline level",
        b'W' => "MWCB status",
        b'K' => "IPO quoting period",
        b'J' => "LULD auction collar",
        b'h' => "Operational halt",
        b'A' => "Add order",
        b'F' => "Add order (MPID)",
        b'E' => "Order executed",
        b'C' => "Order executed (price)",
        b'X' => "Order cancel",
        b'D' => "Order delete",
        b'U' => "Order replace",
        b'P' => "Trade (non-cross)",
        b'Q' => "Cross trade",
        b'B' => "Broken trade",
        b'I' => "NOII",
        b'N' => "Retail price improvement",
        _ => "unknown",
    }
}

fn main() -> io::Result<()> {
    let mut r = BufReader::with_capacity(1 << 20, io::stdin().lock());
    let mut counts = [0u64; 256];
    let mut len_mismatch = 0u64;
    let mut total = 0u64;
    let mut bytes = 0u64;
    let mut payload = [0u8; 65535];
    let start = Instant::now();

    loop {
        let mut hdr = [0u8; 2];
        match r.read_exact(&mut hdr) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => break, // clean end of stream
            Err(e) => return Err(e),
        }
        let len = u16::from_be_bytes(hdr) as usize;
        if len == 0 {
            eprintln!("zero-length frame at message {total}, framing lost");
            break;
        }
        r.read_exact(&mut payload[..len])?;

        let t = payload[0];
        counts[t as usize] += 1;
        match expected_len(t) {
            Some(n) if n as usize == len => {}
            _ => len_mismatch += 1,
        }
        total += 1;
        bytes += 2 + len as u64;
    }

    let secs = start.elapsed().as_secs_f64();
    println!("| Type | Message | Count |");
    println!("|---|---|---|");
    for t in 0..=255u8 {
        let c = counts[t as usize];
        if c > 0 {
            println!("| {} | {} | {} |", t as char, name(t), c);
        }
    }
    println!();
    println!("total messages : {total}");
    println!("bytes read     : {:.2} GB", bytes as f64 / 1e9);
    println!("len mismatches : {len_mismatch}");
    println!(
        "elapsed        : {:.1} s ({:.1} M msgs/s)",
        secs,
        total as f64 / secs / 1e6
    );
    Ok(())
}
