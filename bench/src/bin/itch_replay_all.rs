//! Pass 3 of the NASDAQ ITCH 5.0 trial: replay the top-K symbols' interleaved order flow,
//! one OrderBook per symbol, through the engine.
//!
//! Pass A scans the file: message counts per stock locate and a sample of each symbol's first
//! add prices (to centre its price window). Pass B translates the selected symbols into
//! (book, Command) pairs. Phase 2 then times the engine alone.
//!
//! Usage: itch_replay_all <file.gz> [top_k=64] [runs=5] [max_cmds=20000000]

use std::collections::HashMap;
use std::hint::black_box;
use std::io::{self, BufReader, ErrorKind, Read};
use std::process::{Command as Proc, Stdio};
use std::time::Instant;

use engine::{Command, Event, Order, OrderBook, Side};

/// ITCH prices are u32 in 1/10000 dollar, so 100 units is one cent.
const TICK: u32 = 100;
/// Ticks per book. Prices are rebased into 0..WINDOW.
const WINDOW: u32 = 1 << 15;
/// Add prices sampled per symbol to centre its window.
const SAMPLE: usize = 1024;
/// Take a side-table snapshot every this many commands.
const SNAP_EVERY: usize = 1_000_000;
const NONE: u16 = u16::MAX;

fn be16(b: &[u8]) -> u16 {
    u16::from_be_bytes([b[0], b[1]])
}
fn be32(b: &[u8]) -> u32 {
    u32::from_be_bytes(b[..4].try_into().unwrap())
}
fn be64(b: &[u8]) -> u64 {
    u64::from_be_bytes(b[..8].try_into().unwrap())
}

/// Streams `zcat path`, calling `f` per message until it returns false. Returns messages seen.
fn for_each_msg(path: &str, mut f: impl FnMut(&[u8]) -> bool) -> io::Result<u64> {
    let mut child = Proc::new("zcat").arg(path).stdout(Stdio::piped()).spawn()?;
    let mut r = BufReader::with_capacity(1 << 20, child.stdout.take().unwrap());
    let mut payload = vec![0u8; 65535];
    let mut n = 0u64;
    loop {
        let mut hdr = [0u8; 2];
        match r.read_exact(&mut hdr) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e),
        }
        let len = u16::from_be_bytes(hdr) as usize;
        if len == 0 {
            eprintln!("zero-length frame at message {n}, framing lost");
            break;
        }
        r.read_exact(&mut payload[..len])?;
        n += 1;
        if !f(&payload[..len]) {
            break;
        }
    }
    drop(r);
    let _ = child.kill();
    let _ = child.wait();
    Ok(n)
}

#[derive(Clone, Copy)]
struct Live {
    book: u16,
    side: Side,
    price: u32, // rebased tick
    qty: u32,
}

/// Expected state after `at` commands, taken from the translator's side table.
struct Snap {
    at: usize,
    live: usize,
    qty: u64,
    tops: Vec<(Option<u32>, Option<u32>)>, // (best bid, best ask) per book
}

/// Translation state. ITCH cancels and executions carry quantity deltas while the
/// engine's Modify takes an absolute quantity, so remaining qty is tracked per order.
struct State {
    table: HashMap<u64, Live>,
    cmds: Vec<(u16, Command)>,
    snaps: Vec<Snap>,
    nbooks: usize,
    off_tick: u64,
    out_of_window: u64,
    peak_live: usize,
}

impl State {
    fn add(&mut self, id: u64, book: u16, side: Side, raw: u32, base: u32, qty: u32) {
        if !raw.is_multiple_of(TICK) {
            self.off_tick += 1; // sub-cent price, floored to its tick
        }
        let Some(price) = (raw / TICK).checked_sub(base).filter(|r| *r < WINDOW) else {
            self.out_of_window += 1;
            return;
        };
        self.table.insert(
            id,
            Live {
                book,
                side,
                price,
                qty,
            },
        );
        self.peak_live = self.peak_live.max(self.table.len());
        self.cmds.push((
            book,
            Command::Add(Order {
                id,
                side,
                price,
                qty,
            }),
        ));
    }

    /// E, C and X: reduce a resting order by `by` shares.
    fn reduce(&mut self, id: u64, by: u32) {
        let Some(l) = self.table.get_mut(&id) else {
            return;
        };
        let book = l.book;
        if by >= l.qty {
            self.table.remove(&id);
            self.cmds.push((book, Command::Cancel(id)));
        } else {
            l.qty -= by;
            let new_qty = l.qty;
            self.cmds.push((book, Command::Modify { id, new_qty }));
        }
    }

    fn delete(&mut self, id: u64) {
        if let Some(l) = self.table.remove(&id) {
            self.cmds.push((l.book, Command::Cancel(id)));
        }
    }

    fn snap(&self) -> Snap {
        let mut s = Snap {
            at: self.cmds.len(),
            live: self.table.len(),
            qty: 0,
            tops: vec![(None, None); self.nbooks],
        };
        for l in self.table.values() {
            s.qty += l.qty as u64;
            let t = &mut s.tops[l.book as usize];
            match l.side {
                Side::Bid => t.0 = t.0.max(Some(l.price)),
                Side::Ask => t.1 = Some(t.1.map_or(l.price, |a| a.min(l.price))),
            }
        }
        s
    }
}

fn new_books(n: usize) -> Vec<OrderBook> {
    (0..n)
        .map(|_| OrderBook::with_config(1 << 15, WINDOW as usize))
        .collect()
}

fn replay(cmds: &[(u16, Command)], n: usize) -> (Vec<OrderBook>, u64, u64, f64) {
    let mut books = new_books(n);
    let mut out = Vec::with_capacity(64);
    let (mut fills, mut rejects) = (0u64, 0u64);
    let t = Instant::now();
    for (b, c) in cmds {
        out.clear();
        books[*b as usize].apply_into(*c, &mut out);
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
    (books, fills, rejects, t.elapsed().as_secs_f64())
}

/// Replays again and compares every book with the translator's side table at each checkpoint.
fn check_snaps(cmds: &[(u16, Command)], snaps: &[Snap], n: usize) -> usize {
    let mut books = new_books(n);
    let mut out = Vec::with_capacity(64);
    let mut next = snaps.iter().peekable();
    let mut bad = 0;
    for (i, (b, c)) in cmds.iter().enumerate() {
        out.clear();
        books[*b as usize].apply_into(*c, &mut out);
        while let Some(s) = next.next_if(|s| s.at == i + 1) {
            let live: usize = books.iter().map(|b| b.live_orders()).sum();
            let qty: u64 = books.iter().map(|b| b.total_qty()).sum();
            let mut ok = live == s.live && qty == s.qty;
            for (book, top) in books.iter().zip(&s.tops) {
                ok &= book.best_bid() == top.0 && book.best_ask() == top.1;
            }
            if !ok {
                bad += 1;
                eprintln!(
                    "MISMATCH after {} cmds: engine live {live} qty {qty} vs live {} qty {}",
                    s.at, s.live, s.qty
                );
            }
        }
    }
    for b in &books {
        b.check_invariants();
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

fn latencies(books: &mut [OrderBook], cmds: &[(u16, Command)]) -> Vec<u32> {
    let mut out = Vec::with_capacity(64);
    let mut ns = Vec::with_capacity(cmds.len());
    for (b, c) in cmds {
        out.clear();
        let t = Instant::now();
        books[*b as usize].apply_into(*c, &mut out);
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
    let path = args.next().unwrap_or_else(|| {
        eprintln!("usage: itch_replay_all <file.gz> [top_k=64] [runs=5] [max_cmds=20000000]");
        std::process::exit(2);
    });
    let top_k: usize = args.next().map_or(64, |s| s.parse().expect("top_k"));
    let runs: usize = args.next().map_or(5, |s| s.parse().expect("runs"));
    let max_cmds: usize = args
        .next()
        .map_or(20_000_000, |s| s.parse().expect("max_cmds"));

    // ---- Pass A: per-symbol message counts and price samples ----
    let t0 = Instant::now();
    let mut flow = vec![0u64; 65536];
    let mut samples: Vec<Vec<u32>> = vec![Vec::new(); 65536];
    let mut names = vec![String::new(); 65536];
    let scanned = for_each_msg(&path, |p| {
        let loc = be16(&p[1..3]) as usize;
        match p[0] {
            b'R' => names[loc] = String::from_utf8_lossy(&p[11..19]).trim_end().to_string(),
            b'A' | b'F' => {
                flow[loc] += 1;
                if samples[loc].len() < SAMPLE {
                    samples[loc].push(be32(&p[32..]) / TICK);
                }
            }
            b'E' | b'C' | b'X' | b'D' | b'U' => flow[loc] += 1,
            _ => {}
        }
        true
    })?;
    let mut order: Vec<usize> = (0..65536)
        .filter(|&l| flow[l] > 0 && !samples[l].is_empty())
        .collect();
    order.sort_by_key(|&l| std::cmp::Reverse(flow[l]));
    order.truncate(top_k);

    let mut book_of = vec![NONE; 65536];
    let mut base = Vec::with_capacity(order.len());
    for (i, &l) in order.iter().enumerate() {
        book_of[l] = i as u16;
        let s = &mut samples[l];
        s.sort_unstable();
        base.push(s[s.len() / 2].saturating_sub(WINDOW / 2));
    }
    let n = order.len();
    let sel_flow: u64 = order.iter().map(|&l| flow[l]).sum();
    let all_flow: u64 = flow.iter().sum();
    println!("## Selection\n");
    println!(
        "pass A           : {scanned} messages, {:.1} s",
        t0.elapsed().as_secs_f64()
    );
    println!(
        "books            : {n} symbols, {:.1}% of order-flow messages",
        100.0 * sel_flow as f64 / all_flow as f64
    );
    let top: Vec<String> = order
        .iter()
        .take(5)
        .map(|&l| format!("{} ({})", names[l], flow[l]))
        .collect();
    println!("busiest          : {}", top.join(", "));
    println!();

    // ---- Pass B: translate ----
    let t1 = Instant::now();
    let mut st = State {
        table: HashMap::new(),
        cmds: Vec::with_capacity(max_cmds),
        snaps: Vec::new(),
        nbooks: n,
        off_tick: 0,
        out_of_window: 0,
        peak_live: 0,
    };
    let mut next_snap = SNAP_EVERY;
    let seen = for_each_msg(&path, |p| {
        let loc = be16(&p[1..3]) as usize;
        let b = book_of[loc];
        if b == NONE {
            return true;
        }
        match p[0] {
            b'A' | b'F' => {
                let side = if p[19] == b'B' { Side::Bid } else { Side::Ask };
                st.add(
                    be64(&p[11..]),
                    b,
                    side,
                    be32(&p[32..]),
                    base[b as usize],
                    be32(&p[20..]),
                );
            }
            b'E' | b'C' | b'X' => st.reduce(be64(&p[11..]), be32(&p[19..])),
            b'D' => st.delete(be64(&p[11..])),
            b'U' => {
                let old = be64(&p[11..]);
                if let Some(l) = st.table.get(&old).copied() {
                    st.delete(old);
                    st.add(
                        be64(&p[19..]),
                        l.book,
                        l.side,
                        be32(&p[31..]),
                        base[l.book as usize],
                        be32(&p[27..]),
                    );
                }
            }
            _ => {}
        }
        if st.cmds.len() >= next_snap {
            let s = st.snap();
            st.snaps.push(s);
            next_snap += SNAP_EVERY;
        }
        st.cmds.len() < max_cmds
    })?;
    let truncated = st.cmds.len() >= max_cmds;
    let cmds = std::mem::take(&mut st.cmds);
    let (mut adds, mut cancels, mut mods) = (0u64, 0u64, 0u64);
    for (_, c) in &cmds {
        match c {
            Command::Add(_) => adds += 1,
            Command::Cancel(_) => cancels += 1,
            _ => mods += 1,
        }
    }
    println!("## Translation\n");
    println!(
        "pass B           : {seen} messages, {:.1} s",
        t1.elapsed().as_secs_f64()
    );
    println!(
        "commands         : {} (add {adds}, cancel {cancels}, modify {mods}), {} B each",
        cmds.len(),
        std::mem::size_of::<(u16, Command)>()
    );
    println!(
        "truncated        : {}",
        if truncated {
            "yes, stopped at max_cmds (rest of the day not replayed)"
        } else {
            "no, full day"
        }
    );
    println!("peak live orders : {}", st.peak_live);
    println!("sub-cent floored : {}", st.off_tick);
    println!("out of window    : {}", st.out_of_window);
    println!();

    // ---- Phase 2: engine only ----
    let _ = replay(&cmds, n); // warmup, discarded
    let mut mops = Vec::with_capacity(runs);
    let mut last = None;
    for _ in 0..runs {
        let (books, fills, rejects, secs) = replay(&cmds, n);
        mops.push(cmds.len() as f64 / secs / 1e6);
        last = Some((books, fills, rejects));
    }
    println!(
        "runs (M cmds/s)  : {}",
        mops.iter()
            .map(|m| format!("{m:.1}"))
            .collect::<Vec<_>>()
            .join(" ")
    );
    mops.sort_by(|a, b| a.partial_cmp(b).unwrap());
    println!("## Replay throughput ({n} books, {runs} runs, median / min..max)\n");
    println!("| M cmds/s | min..max | ns/cmd |");
    println!("|---|---|---|");
    let med = mops[mops.len() / 2];
    println!(
        "| {med:.1} | {:.1}..{:.1} | {:.0} |\n",
        mops[0],
        mops[mops.len() - 1],
        1000.0 / med
    );

    // ---- Final-state check, then drain so the latency pass runs on faulted-in memory ----
    let (mut books, fills, rejects) = last.unwrap();
    let live: usize = books.iter().map(|b| b.live_orders()).sum();
    let qty: u64 = books.iter().map(|b| b.total_qty()).sum();
    let want_qty: u64 = st.table.values().map(|l| l.qty as u64).sum();
    let mut out = Vec::with_capacity(64);
    let final_ok = live == st.table.len() && qty == want_qty;
    for (id, l) in &st.table {
        out.clear();
        books[l.book as usize].apply_into(Command::Cancel(*id), &mut out);
    }
    let drained: usize = books.iter().map(|b| b.live_orders()).sum();

    // ---- Latency, timer overhead subtracted ----
    let over = timer_overhead();
    let ns = latencies(&mut books, &cmds);
    println!("## Latency per command (ns, timer overhead {over} ns subtracted)\n");
    println!("| Command | Count | p50 | p90 | p99 | p99.9 | max |");
    println!("|---|---|---|---|---|---|---|");
    let mut rows: Vec<Vec<u32>> = vec![Vec::new(); 4];
    for ((_, c), &d) in cmds.iter().zip(&ns) {
        let d = d.saturating_sub(over);
        let k = match c {
            Command::Add(_) => 0,
            Command::Cancel(_) => 1,
            _ => 2,
        };
        rows[k].push(d);
        rows[3].push(d);
    }
    for (name, v) in ["add", "cancel", "modify", "all"]
        .iter()
        .zip(rows.iter_mut())
    {
        if v.is_empty() {
            continue;
        }
        v.sort_unstable();
        println!(
            "| {name} | {} | {} | {} | {} | {} | {} |",
            v.len(),
            pct(v, 0.50),
            pct(v, 0.90),
            pct(v, 0.99),
            pct(v, 0.999),
            v[v.len() - 1]
        );
    }
    println!();

    // ---- Validation ----
    println!("## Validation\n");
    println!("fills            : {fills}  (expect 0: ITCH orders never cross)");
    println!("rejects          : {rejects}  (expect 0)");
    println!(
        "final state      : live {live} vs {}, qty {qty} vs {want_qty} ({})",
        st.table.len(),
        if final_ok { "ok" } else { "MISMATCH" }
    );
    println!("drained          : {drained} live after cancelling everything (expect 0)");
    let bad = check_snaps(&cmds, &st.snaps, n);
    println!(
        "checkpoints      : {} taken, {bad} mismatches (expect 0)",
        st.snaps.len()
    );
    println!("invariants       : ok");
    Ok(())
}
