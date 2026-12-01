//! `rip-netcheck`: offline evaluation of NNUE networks on a held-out test set. See
//! `src/netcheck/mod.rs`.

use std::fmt::Write as _;
use std::fs::File;
use std::io::BufReader;
use std::path::Path;
use std::time::Instant;

use suprah::netcheck::groups::GROUP_NAMES;
use suprah::netcheck::metrics::{Report, WDL_LAMBDAS};
use suprah::netcheck::runner::{self, GroupSums, NamedNet};
use suprah::nnue_service::{NNUE_HIDDEN_SIZE, NNUENetwork, net_fingerprint};

const USAGE: &str = "\
rip-netcheck - offline evaluation of NNUE networks on a held-out test set

Commands:
  eval --data FILE --net PATH [--net PATH ...] [--limit N] [--threads N] [--nice N]
       [--json FILE] [--groups]
         evaluate every network on the first N lines (all without --limit) of FILE, a text set
         `fen | score | result` as rip-datagen writes it; prints one row per network, with
         --groups also one table per group; --json writes every group of every network
  help   this overview

A network is named after the folder of its quantised.bin (else the file name). This build reads
networks with the hidden size it was compiled for and refuses any other; build with
`--features hidden256` for the 256-neuron networks. Defaults: --threads 12, --nice 19.
";

#[derive(Debug, Default)]
struct Options {
    data: Option<String>,
    nets: Vec<String>,
    limit: Option<u64>,
    threads: usize,
    nice: i32,
    json: Option<String>,
    groups: bool,
}

fn parse(args: &[String]) -> Result<Options, String> {
    let mut o = Options { threads: 12, nice: 19, ..Default::default() };
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let mut value = || iter.next().cloned().ok_or_else(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--data" => o.data = Some(value()?),
            "--net" => o.nets.push(value()?),
            "--limit" => o.limit = Some(value()?.parse().map_err(|_| "--limit needs a number")?),
            "--threads" => o.threads = value()?.parse().map_err(|_| "--threads needs a number")?,
            "--nice" => o.nice = value()?.parse().map_err(|_| "--nice needs a number")?,
            "--json" => o.json = Some(value()?),
            "--groups" => o.groups = true,
            other => return Err(format!("unknown option {other}")),
        }
    }
    if o.data.is_none() || o.nets.is_empty() {
        return Err("eval needs --data and at least one --net".into());
    }
    if o.threads == 0 || !(0..=19).contains(&o.nice) {
        return Err("--threads must be at least 1 and --nice in 0..=19".into());
    }
    Ok(o)
}

/// The run name of a network: the folder of `.../<run>/quantised.bin`, else the file stem.
fn net_name(path: &str) -> String {
    let p = Path::new(path);
    let folder = p.parent().and_then(|d| d.file_name()).map(|s| s.to_string_lossy().into_owned());
    match (p.file_name().map(|f| f == "quantised.bin"), folder) {
        (Some(true), Some(folder)) => folder,
        _ => p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| path.into()),
    }
}

fn header() -> String {
    let wdl: Vec<String> = WDL_LAMBDAS.iter().map(|l| format!("wdl{l:.1}x1000")).collect();
    format!("{:<28} {:>10} {:>8} {:>13} {:>12} {} {:>7}",
        "net", "n", "mae_cp", "score_mse1000", "result_xent", wdl.iter().map(|w| format!("{w:>12}")).collect::<Vec<_>>().join(" "), "corr")
}

fn row(name: &str, r: &Report) -> String {
    let wdl: Vec<String> = r.wdl_mse.iter().map(|v| format!("{:>12.4}", v * 1000.0)).collect();
    format!("{:<28} {:>10} {:>8.2} {:>13.4} {:>12.5} {} {:>7.4}",
        name, r.n, r.mae_cp, r.score_mse * 1000.0, r.result_xent, wdl.join(" "), r.corr)
}

fn json_report(r: &Report) -> String {
    let wdl: Vec<String> = WDL_LAMBDAS.iter().zip(r.wdl_mse)
        .map(|(l, v)| format!("\"{l:.1}\": {v:.9}")).collect();
    let corr = if r.corr.is_finite() { format!("{:.9}", r.corr) } else { "null".into() };
    format!("{{\"n\": {}, \"mae_cp\": {:.6}, \"score_mse\": {:.9}, \"result_xent\": {:.9}, \"wdl_mse\": {{{}}}, \"corr\": {corr}}}",
        r.n, r.mae_cp, r.score_mse, r.result_xent, wdl.join(", "))
}

fn json(o: &Options, nets: &[(String, String, u32)], sums: &[GroupSums], skipped: u64) -> String {
    let mut s = String::new();
    let _ = write!(s, "{{\n  \"tool\": \"rip-netcheck\",\n  \"engine\": \"{}\",\n  \"hidden\": {},\n  \"data\": \"{}\",\n  \"limit\": {},\n  \"skipped_lines\": {},\n  \"nets\": [",
        env!("CARGO_PKG_VERSION"), NNUE_HIDDEN_SIZE, o.data.as_deref().unwrap_or(""),
        o.limit.map_or("null".to_string(), |l| l.to_string()), skipped);
    for (i, ((name, path, fnv), groups)) in nets.iter().zip(sums).enumerate() {
        let _ = write!(s, "{}\n    {{\"name\": \"{name}\", \"path\": \"{path}\", \"fnv\": \"{fnv:08x}\", \"groups\": {{",
            if i > 0 { "," } else { "" });
        let entries: Vec<String> = GROUP_NAMES.iter().zip(groups)
            .filter_map(|(g, sum)| sum.report().map(|r| format!("\n      \"{g}\": {}", json_report(&r))))
            .collect();
        let _ = write!(s, "{}\n    }}}}", entries.join(","));
    }
    s.push_str("\n  ]\n}\n");
    s
}

fn eval(o: Options) -> Result<(), String> {
    #[cfg(unix)]
    suprah::datagen::control::lower_priority(o.nice)?;
    rayon::ThreadPoolBuilder::new().num_threads(o.threads).build_global().map_err(|e| e.to_string())?;

    let mut named = Vec::new();
    let mut meta = Vec::new();
    for path in &o.nets {
        let bytes = std::fs::read(path).map_err(|e| format!("cannot read {path}: {e}"))?;
        let net = NNUENetwork::load_from_bytes(&bytes)
            .map_err(|e| format!("{path}: {e} (this build reads {NNUE_HIDDEN_SIZE}-neuron networks)"))?;
        let name = net_name(path);
        meta.push((name.clone(), path.clone(), net_fingerprint(&bytes)));
        named.push(NamedNet { name, net });
    }

    let data = o.data.as_deref().unwrap_or_default();
    let file = File::open(data).map_err(|e| format!("cannot open {data}: {e}"))?;
    let start = Instant::now();
    let out = runner::run(BufReader::with_capacity(1 << 20, file), &named, o.limit).map_err(|e| e.to_string())?;
    let secs = start.elapsed().as_secs_f64();

    println!("{}", header());
    for (n, sums) in named.iter().zip(&out.sums) {
        if let Some(r) = sums[0].report() {
            println!("{}", row(&n.name, &r));
        }
    }
    if o.groups {
        for (g, group) in GROUP_NAMES.iter().enumerate().skip(1) {
            println!("\n[{group}]");
            println!("{}", header());
            for (n, sums) in named.iter().zip(&out.sums) {
                if let Some(r) = sums[g].report() {
                    println!("{}", row(&n.name, &r));
                }
            }
        }
    }
    let positions = out.sums.first().map_or(0, |s| s[0].n);
    eprintln!("{positions} positions x {} nets in {secs:.1} s, {} malformed lines skipped", named.len(), out.skipped);

    if let Some(path) = &o.json {
        std::fs::write(path, json(&o, &meta, &out.sums, out.skipped)).map_err(|e| format!("cannot write {path}: {e}"))?;
    }
    Ok(())
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("eval") => parse(&args[1..]).and_then(eval),
        Some("help") | Some("--help") | Some("-h") | None => {
            print!("{USAGE}");
            Ok(())
        }
        Some(other) => Err(format!("unknown command {other}; see `rip-netcheck help`")),
    };
    if let Err(e) = result {
        eprintln!("rip-netcheck: {e}");
        std::process::exit(2);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_network_is_named_after_its_run_folder() {
        assert_eq!(net_name("nnue_nets/r5rnd1gw02/r5rnd1gw02-100/quantised.bin"), "r5rnd1gw02-100");
        assert_eq!(net_name("eval_models/quantised256.bin"), "quantised256");
    }

    #[test]
    fn options_need_data_and_a_network() {
        assert!(parse(&args(&["--data", "x"])).is_err());
        assert!(parse(&args(&["--net", "n"])).is_err());
        let o = parse(&args(&["--data", "x", "--net", "a", "--net", "b", "--limit", "5", "--groups"])).unwrap();
        assert_eq!((o.nets.len(), o.limit, o.groups, o.threads, o.nice), (2, Some(5), true, 12, 19));
        assert!(parse(&args(&["--data", "x", "--net", "a", "--threads", "0"])).is_err());
        assert!(parse(&args(&["--data", "x", "--net", "a", "--bogus"])).is_err());
    }
}
