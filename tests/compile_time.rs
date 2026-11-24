//! Compile time of the cranelift backend must stay roughly linear in the size of the program: a
//! few hundred lines of awk (reports, log parsing) used to take seconds to JIT.
use assert_cmd::Command;
use std::io::Write;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const N: usize = 400;

/// Generous enough for slow or loaded CI machines (`cargo test` runs other test binaries' zawk
/// processes concurrently); before the fix these programs took 5-11s in release.
fn budget() -> Duration {
    if cfg!(debug_assertions) {
        Duration::from_secs(15)
    } else {
        Duration::from_secs(3)
    }
}

/// The cases run one at a time so that each one measures its own compile time, not the time spent
/// competing with the other cases in this binary for CPU.
static SERIAL: Mutex<()> = Mutex::new(());

fn line(i: usize, src: &str) -> String {
    format!(
        "s{i} = substr({src}, 2, 3); t{i} = toupper(s{i}); if (t{i} ~ /EL/) a[{i}] = t{i}; n += length(a[{i}])"
    )
}

fn run(prog: &str, backend: &str) -> (String, Duration) {
    // Pass the program in a file: Linux limits a single argument to 128KiB (MAX_ARG_STRLEN).
    let mut file = tempfile::NamedTempFile::new().unwrap();
    file.write_all(prog.as_bytes()).unwrap();
    let start = Instant::now();
    let out = Command::cargo_bin("zawk")
        .unwrap()
        .arg(backend)
        .arg("-f")
        .arg(file.path())
        .write_stdin("hello\n")
        .output()
        .unwrap();
    let elapsed = start.elapsed();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    (String::from_utf8(out.stdout).unwrap(), elapsed)
}

fn check(prog: &str, expected: &str) {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (interp, _) = run(prog, "-Binterp");
    assert_eq!(interp, expected);
    let (cranelift, elapsed) = run(prog, "-Bcranelift");
    assert_eq!(cranelift, expected);
    assert!(
        elapsed < budget(),
        "cranelift took {elapsed:?} for a {N}-line program (budget {:?})",
        budget()
    );
}

#[test]
fn long_begin_block() {
    let body: Vec<_> = (0..N).map(|i| line(i, "\"hello\"")).collect();
    let prog = format!("BEGIN {{\n{}\nprint n\n}}", body.join("\n"));
    check(&prog, &format!("{}\n", 3 * N));
}

#[test]
fn many_rules() {
    let rules: Vec<_> = (0..N)
        .map(|i| format!("NR==1 {{ {} }}", line(i, "$0")))
        .collect();
    let prog = format!("{}\nEND {{ print n }}", rules.join("\n"));
    check(&prog, &format!("{}\n", 3 * N));
}

/// Long chains of `&&`/`||`/`?:` used to get a dead phi node per temporary at every enclosing join
/// point: 2000 terms meant 2 million phis and several seconds of compile time.
#[test]
fn long_boolean_chains() {
    let terms = 2000;
    let and: Vec<_> = (0..terms).map(|i| format!("$1 > {}", i - terms)).collect();
    let or: Vec<_> = (0..terms).map(|i| format!("$1 == \"x{i}\"")).collect();
    let ite: Vec<_> = (0..terms).map(|i| format!("$1 == {i} ? {i} :")).collect();
    let prog = format!(
        "{{ x = {}; if ({}) y = 1; else y = 2; z = {} -1; print x, y, z }}",
        and.join(" && "),
        or.join(" || "),
        ite.join(" ")
    );
    check(&prog, "1 2 -1\n");
}

/// Every integer `+`/`-`/`*` used to split the block for its overflow check, and the cranelift
/// frontend keeps per-variable state for every block: 25000 statements took 3-6GB of memory.
#[test]
fn long_integer_arithmetic() {
    let n = 25000;
    let stmts: Vec<_> = (0..n).map(|i| format!("y{i} = x + {i}")).collect();
    let prog = format!(
        "BEGIN {{ x = 1\n{}\nprint y7, y{} }}",
        stmts.join("\n"),
        n - 1
    );
    check(&prog, &format!("8 {n}\n"));
}

/// Thousands of rules each bumping its own counter keep thousands of values live across thousands
/// of blocks; register allocation for 5000 such rules took over a minute and several GB.
#[test]
fn thousands_of_counters() {
    let n = 3000;
    let rules: Vec<_> = (0..n)
        .map(|i| format!("$1 != \"k{i}\" {{ c{i}++ }}"))
        .collect();
    let prog = format!("{}\nEND {{ print c3 + c4 }}", rules.join("\n"));
    check(&prog, "2\n");
    // The same, with the counters as globals (they are read by a function).
    let sum: Vec<_> = (0..n).map(|i| format!("c{i}")).collect();
    let prog = format!(
        "function total() {{ return {} }}\n{}\nEND {{ print total() }}",
        sum.join(" + "),
        rules.join("\n")
    );
    check(&prog, &format!("{n}\n"));
}

/// Hundreds of called functions are compiled in parallel, and the huge loop-free `BEGIN` block
/// calling them uses the `single_pass` register allocator (see `SINGLE_PASS_MIN_INSTS` in
/// `codegen/clif.rs`).
#[test]
fn many_functions() {
    let n = 300;
    let funcs: Vec<_> = (0..n)
        .map(|i| {
            format!(
                "function g{i}(s,  t) {{ t = substr(s, {}, 3); gsub(/a/, \"b\", t); return t \"{i}\" }}",
                i % 5 + 1
            )
        })
        .collect();
    let calls: Vec<_> = (0..n)
        .map(|i| format!("x = x g{i}(\"abcabc{i}\")"))
        .collect();
    let prog = format!(
        "{}\nBEGIN {{\n{}\nprint length(x), substr(x, 1, 8), substr(x, length(x) - 5) }}",
        funcs.join("\n"),
        calls.join("\n")
    );
    check(&prog, "1690 bbc0bcb1 bc2299\n");
}
