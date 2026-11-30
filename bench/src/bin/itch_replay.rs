//! Pass 2 of the NASDAQ ITCH 5.0 trial: replay one symbol's order flow through the engine.
//!
//! Phase 1 (untimed) streams the decompressed ITCH file from stdin, keeps one symbol and
//! translates its messages into engine commands. Phase 2 times the engine alone.
//!
//! Usage: zcat data/01302019.NASDAQ_ITCH50.gz | itch_replay AAPL [runs]

use std::collections::HashMap;
use std::hint::black_box;
use std::io::{self, BufReader, ErrorKind, Read};
use std::time::Instant;

use engine::{Command, Event, Order, OrderBook, Side};

/// ITCH prices are u32 in 1/10000 dollar, so 100 units is one cent.
const TICK: u32 = 100;
/// Ladder size. Ticks at or above this ($2621.43) are dropped.
const MAX_LEVELS: usize = 1 << 18;
/// Take a side-table snapshot every this many commands.
const SNAP_EVERY: usize = 100_000;

fn be16(b: &[u8]) -> u16 {
    u16::from_be_bytes([b[0], b[1]])
}
fn be32(b: &[u8]) -> u32 {
    u32::from_be_bytes(b[..4].try_into().unwrap())
}
fn be64(b: &[u8]) -> u64 {
    u64::from_be_bytes(b[..8].try_into().unwrap())
}

#[derive(Clone, Copy)]
struct Live {
    side: Side,
    price: u32,
    qty: u32,
}

/// Expected book state after `at` commands, taken from the translator's side table.
struct Snap {
    at: usize,
    live: usize,
    qty: u64,
    bid: Option<u32>,
    ask: Option<u32>,
}

/// Translation state. ITCH cancels and executions carry quantity deltas while the
/// engine's Modify takes an absolute quantity, so remaining qty is tracked per order.
struct State {
    table: HashMap<u64, Live>,
    cmds: Vec<Command>,
    snaps: Vec<Snap>,
    ticks: Vec<u32>,
    off_tick: u64,
    out_of_range: u64,
    peak_live: usize,
    lo: u32,
    hi: u32,
}

impl State {
    fn add(&mut self, id: u64, side: Side, raw: u32, qty: u32) {
        if !raw.is_multiple_of(TICK) {
            self.off_tick += 1; // sub-cent price, floored to its tick
        }
        let tick = raw / TICK;
        if tick as usize >= MAX_LEVELS {
            self.out_of_range += 1;
            return;
        }
        self.lo = self.lo.min(tick);
        self.hi = self.hi.max(tick);
        self.table.insert(
            id,
            Live {
                side,
                price: tick,
                qty,
            },
        );
        self.ticks.push(tick);
        self.peak_live = self.peak_live.max(self.table.len());
        self.cmds.push(Command::Add(Order {
            id,
            side,
            price: tick,
            qty,
        }));
    }

    /// E, C and X: reduce a resting order by `by` shares.
    fn reduce(&mut self, id: u64, by: u32) {
        let Some(l) = self.table.get_mut(&id) else {
            return;
        };
        if by >= l.qty {
            self.table.remove(&id);
            self.cmds.push(Command::Cancel(id));
        } else {
            l.qty -= by;
            let new_qty = l.qty;
            self.cmds.push(Command::Modify { id, new_qty });
        }
    }

    fn delete(&mut self, id: u64) {
        if self.table.remove(&id).is_some() {
            self.cmds.push(Command::Cancel(id));
        }
    }

    fn snap(&self) -> Snap {
        let mut s = Snap {
            at: self.cmds.len(),
            live: self.table.len(),
            qty: 0,
            bid: None,
            ask: None,
        };
        for l in self.table.values() {
            s.qty += l.qty as u64;
            match l.side {
                Side::Bid => s.bid = s.bid.max(Some(l.price)),
                Side::Ask => s.ask = Some(s.ask.map_or(l.price, |a| a.min(l.price))),
            }
        }
        s
    }
}

fn new_book() -> OrderBook {
    OrderBook::with_config(1 << 18, MAX_LEVELS)
}

fn replay(cmds: &[Command]) -> (OrderBook, u64, u64, f64) {
    let mut book = new_book();
    let mut out = Vec::with_capacity(64);
    let (mut fills, mut rejects) = (0u64, 0u64);
    let t = Instant::now();
    for c in cmds {
        out.clear();
        book.apply_into(*c, &mut out);
        if !out.is_empty() {
            for e in &out {
                match e {
                    Event::Fill(_) => fills += 1,
                    Event::Rejected { .. } => rejects += 1,
                }
            }
        }
        black_box(&out);
    }
    (book, fills, rejects, t.elapsed().as_secs_f64())
}

/// Replays again and compares the engine with the translator's side table at every checkpoint.
fn check_snaps(cmds: &[Command], snaps: &[Snap]) -> usize {
    let mut book = new_book();
    let mut out = Vec::with_capacity(64);
    let mut next = snaps.iter().peekable();
    let mut bad = 0;
    for (i, c) in cmds.iter().enumerate() {
        out.clear();
        book.apply_into(*c, &mut out);
        while let Some(s) = next.next_if(|s| s.at == i + 1) {
            book.check_invariants();
            let ok = book.live_orders() == s.live
                && book.total_qty() == s.qty
                && book.best_bid() == s.bid
                && book.best_ask() == s.ask;
            if !ok {
                bad += 1;
                eprintln!(
                    "MISMATCH after {} cmds: engine live {} qty {} bid {:?} ask {:?} vs live {} qty {} bid {:?} ask {:?}",
                    s.at,
                    book.live_orders(),
                    book.total_qty(),
                    book.best_bid(),
                    book.best_ask(),
                    s.live,
                    s.qty,
                    s.bid,
                    s.ask
                );
            }
        }
    }
    bad
}

fn timer_overhead() -> u32 {
    let mut v: Vec<u32> = (0..100_000)
        .map(|_| Instant::now().elapsed().as_nanos() as u32)
        .collect();
    v.sort_unstable();
    v[v.len() / 2]
}

fn latencies(book: &mut OrderBook, cmds: &[Command]) -> Vec<u32> {
    let mut out = Vec::with_capacity(64);
    let mut ns = Vec::with_capacity(cmds.len());
    for c in cmds {
        out.clear();
        let t = Instant::now();
        book.apply_into(*c, &mut out);
        let d = t.elapsed().as_nanos() as u32;
        black_box(&out);
        ns.push(d);
    }
    ns
}

fn pct(v: &[u32], p: f64) -> u32 {
    v[((v.len() - 1) as f64 * p) as usize]
}

fn main() -> io::Result<()> {
    let mut args = std::env::args().skip(1);
    let symbol = args.next().unwrap_or_else(|| {
        eprintln!("usage: zcat <file>.gz | itch_replay <SYMBOL> [runs]");
        std::process::exit(2);
    });
    let runs: usize = args.next().map(|s| s.parse().expect("runs")).unwrap_or(5);

    // ---- Phase 1: parse and translate (untimed for the engine) ----
    let mut r = BufReader::with_capacity(1 << 20, io::stdin().lock());
    let mut payload = [0u8; 65535];
    let mut locate: Option<u16> = None;
    let mut st = State {
        table: HashMap::new(),
        cmds: Vec::new(),
        snaps: Vec::new(),
        ticks: Vec::new(),
        off_tick: 0,
        out_of_range: 0,
        peak_live: 0,
        lo: u32::MAX,
        hi: 0,
    };
    let mut scanned = 0u64;
    let mut next_snap = SNAP_EVERY;
    let t0 = Instant::now();

    loop {
        let mut hdr = [0u8; 2];
        match r.read_exact(&mut hdr) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e),
        }
        let len = u16::from_be_bytes(hdr) as usize;
        if len == 0 {
            eprintln!("zero-length frame at message {scanned}, framing lost");
            break;
        }
        r.read_exact(&mut payload[..len])?;
        scanned += 1;

        let p = &payload[..len];
        let mine = locate == Some(be16(&p[1..3]));
        match p[0] {
            b'R' => {
                let s = &p[11..19];
                let n = s.iter().rposition(|&c| c != b' ').map_or(0, |i| i + 1);
                if locate.is_none() && &s[..n] == symbol.as_bytes() {
                    locate = Some(be16(&p[1..3]));
                }
            }
            b'A' | b'F' if mine => {
                let side = if p[19] == b'B' { Side::Bid } else { Side::Ask };
                st.add(be64(&p[11..]), side, be32(&p[32..]), be32(&p[20..]));
            }
            b'E' | b'C' | b'X' if mine => st.reduce(be64(&p[11..]), be32(&p[19..])),
            b'D' if mine => st.delete(be64(&p[11..])),
            b'U' if mine => {
                let old = be64(&p[11..]);
                if let Some(l) = st.table.get(&old).copied() {
                    st.delete(old);
                    st.add(be64(&p[19..]), l.side, be32(&p[31..]), be32(&p[27..]));
                }
            }
            _ => {}
        }

        if st.cmds.len() >= next_snap {
            let s = st.snap();
            st.snaps.push(s);
            next_snap += SNAP_EVERY;
        }
    }

    let Some(loc) = locate else {
        eprintln!("symbol {symbol} not found in stock directory");
        std::process::exit(1);
    };
    let cmds = st.cmds;
    let (mut adds, mut cancels, mut mods) = (0u64, 0u64, 0u64);
    for c in &cmds {
        match c {
            Command::Add(_) => adds += 1,
            Command::Cancel(_) => cancels += 1,
            _ => mods += 1,
        }
    }
    println!("## Translation ({symbol}, locate {loc})\n");
    println!("messages scanned : {scanned}");
    println!("parse+translate  : {:.1} s", t0.elapsed().as_secs_f64());
    println!(
        "commands         : {} (add {adds}, cancel {cancels}, modify {mods}), {} B each",
        cmds.len(),
        std::mem::size_of::<Command>()
    );
    println!("tick range       : {}..{}", st.lo, st.hi);
    println!("peak live orders : {}", st.peak_live);
    println!("sub-cent floored : {}", st.off_tick);
    println!("out of range     : {}", st.out_of_range);
    let mut t = st.ticks.clone();
    t.sort_unstable();
    if !t.is_empty() {
        println!(
            "add tick p0.1/p50/p99.9 : {} / {} / {}",
            t[t.len() / 1000],
            t[t.len() / 2],
            t[t.len() - 1 - t.len() / 1000]
        );
    }
    println!();

    // ---- Phase 2: engine only ----
    let _ = replay(&cmds); // warmup, discarded
    let mut mops = Vec::with_capacity(runs);
    let mut last = None;
    for _ in 0..runs {
        let (book, fills, rejects, secs) = replay(&cmds);
        mops.push(cmds.len() as f64 / secs / 1e6);
        last = Some((book, fills, rejects));
    }
    println!(
        "runs (M cmds/s)  : {}",
        mops.iter()
            .map(|m| format!("{m:.1}"))
            .collect::<Vec<_>>()
            .join(" ")
    );
    mops.sort_by(|a, b| a.partial_cmp(b).unwrap());
    println!("## Replay throughput ({runs} runs, median / min..max)\n");
    println!("| Symbol | M cmds/s | min..max |");
    println!("|---|---|---|");
    println!(
        "| {symbol} | {:.1} | {:.1}..{:.1} |\n",
        mops[mops.len() / 2],
        mops[0],
        mops[mops.len() - 1]
    );

    // ---- Latency, timer overhead subtracted ----
    // An emptied book already has its memory faulted in, so the tail is not page-fault noise.
    let (mut book, fills, rejects) = last.unwrap();
    let mut fresh;
    let lat_book = if book.live_orders() == 0 {
        &mut book
    } else {
        fresh = new_book();
        &mut fresh
    };
    let over = timer_overhead();
    let ns = latencies(lat_book, &cmds);
    println!("## Latency per command (ns, timer overhead {over} ns subtracted)\n");
    println!("| Command | Count | p50 | p90 | p99 | p99.9 | max |");
    println!("|---|---|---|---|---|---|---|");
    let names = ["add", "cancel", "modify"];
    let mut rows: Vec<Vec<u32>> = vec![Vec::new(); 3];
    let mut all = Vec::with_capacity(ns.len());
    for (c, &d) in cmds.iter().zip(&ns) {
        let d = d.saturating_sub(over);
        let k = match c {
            Command::Add(_) => 0,
            Command::Cancel(_) => 1,
            _ => 2,
        };
        rows[k].push(d);
        all.push(d);
    }
    rows.push(all);
    let names: Vec<&str> = names.iter().copied().chain(["all"]).collect();
    for (n, v) in names.iter().zip(rows.iter_mut()) {
        if v.is_empty() {
            continue;
        }
        v.sort_unstable();
        println!(
            "| {n} | {} | {} | {} | {} | {} | {} |",
            v.len(),
            pct(v, 0.50),
            pct(v, 0.90),
            pct(v, 0.99),
            pct(v, 0.999),
            v[v.len() - 1]
        );
    }
    println!();

    // ---- Validation against the translator's own bookkeeping ----
    let want_qty: u64 = st.table.values().map(|l| l.qty as u64).sum();
    println!("## Validation\n");
    println!("fills            : {fills}  (expect 0: ITCH orders never cross)");
    println!("rejects          : {rejects}  (expect 0)");
    println!(
        "live orders      : engine {} vs expected {}",
        book.live_orders(),
        st.table.len()
    );
    println!(
        "total qty        : engine {} vs expected {}",
        book.total_qty(),
        want_qty
    );
    println!(
        "best bid / ask   : {:?} / {:?}",
        book.best_bid(),
        book.best_ask()
    );
    let bad = check_snaps(&cmds, &st.snaps);
    println!(
        "checkpoints      : {} taken, {} mismatches (expect 0)",
        st.snaps.len(),
        bad
    );
    book.check_invariants();
    println!("invariants       : ok");
    Ok(())
}
