use assert_cmd::Command;
use std::fs::{File, read_to_string};
use std::io::Write;
use tempfile::tempdir;

const BACKEND_ARGS: &[&str] = &["-Binterp", "-Bcranelift"];

// A simple function that looks for the "constant folded" regex instructions in the generated
// output. This is a function that is possible to fool: test cases should be mindful of how it is
// implemented to ensure it is testing what is intended.
fn assert_folded(p: &str) {
    let prog: String = p.into();
    let out = String::from_utf8(
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(prog)
            .arg(String::from("--dump-bytecode"))
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    assert!(out.contains("MatchConst") || out.contains("StartsWithConst"))
}

// Compare two byte slices, up to reordering the lines of each.
fn unordered_output_equals(bs1: &[u8], bs2: &[u8]) {
    let mut lines1: Vec<_> = bs1.split(|x| *x == b'\n').collect();
    let mut lines2: Vec<_> = bs2.split(|x| *x == b'\n').collect();
    lines1.sort();
    lines2.sort();
    if lines1 != lines2 {
        let pretty_1: Vec<_> = lines1.into_iter().map(String::from_utf8_lossy).collect();
        let pretty_2: Vec<_> = lines2.into_iter().map(String::from_utf8_lossy).collect();
        panic!("expected (in any order) {:?}, got {:?}", pretty_1, pretty_2);
    }
}

#[test]
fn constant_regex_folded() {
    // NB: 'function unused()' forces `x` to be global
    let prog: String = r#"function unused() { print x; }
BEGIN {
    x = "hi";
    x=ARGV[1];
    print("h" ~ x);
}"#
    .into();
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(String::from(*backend_arg))
            .arg(prog.clone())
            .arg(String::from("h"))
            .assert()
            .stdout(String::from("1\n"));
    }
    {
        assert_folded(
            r#"function unused() { print x; }
    BEGIN { x = "hi"; print("h" ~ x); }"#,
        );
        assert_folded(r#"BEGIN { x = "hi"; x = "there"; print("h" ~ x); }"#);
    }
}

#[test]
fn simple_fi() {
    let input = r#"Item,Count
    carrots,2
    potato chips,3
    custard,1"#;
    let expected = "6 3\n";

    let tmpdir = tempdir().unwrap();
    let data_fname = tmpdir.path().join("numbers");
    {
        let mut file = File::create(data_fname.clone()).unwrap();
        file.write_all(input.as_bytes()).unwrap();
    }
    let prog: String = r#"{n+=$FI["Count"]} END { print n, NR; }"#.into();
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(String::from(*backend_arg))
            .arg(String::from("-icsv"))
            .arg(String::from("-H"))
            .arg(prog.clone())
            .arg(fname_to_string(&data_fname))
            .assert()
            .stdout(expected);
    }
}

#[test]
fn fi_header_per_file() {
    let tmpdir = tempdir().unwrap();
    let h1 = tmpdir.path().join("h1.csv");
    let h2 = tmpdir.path().join("h2.csv");
    let h0 = tmpdir.path().join("h0.csv");
    let bom = tmpdir.path().join("bom.csv");
    std::fs::write(&h1, "id,name,x\n1,a,p\n").unwrap();
    // The columns of a later file may be in a different order.
    std::fs::write(&h2, "x,name,id\nq,c,3\nr,d,4\n").unwrap();
    // A file with only a header line.
    std::fs::write(&h0, "id,name\n").unwrap();
    // Excel writes a UTF-8 byte order mark.
    std::fs::write(&bom, "\u{feff}id,name\n5,e\n").unwrap();
    let prog =
        r#"{print FILENAME ~ /h2/, NR, FNR, $FI["id"], $FI["name"], $FI["x"]} END {print NR, FNR}"#;
    let expected = "0 1 1 1 a p\n1 2 1 3 c q\n1 3 2 4 d r\n3 0\n";
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .args([*backend_arg, "-icsv", "-H", prog])
            .args([&h0, &h1, &h2, &h0])
            .assert()
            .stdout(expected);
        Command::cargo_bin("zawk")
            .unwrap()
            .args([
                *backend_arg,
                "-icsv",
                "-H",
                r#"{print $FI["id"] $FI["name"]}"#,
            ])
            .args([&bom, &h1, &bom])
            .assert()
            .stdout("5e\n1a\n5e\n");
    }
}

#[test]
fn fi_header_missing_column_per_file() {
    let tmpdir = tempdir().unwrap();
    let h1 = tmpdir.path().join("h1.csv");
    let h2 = tmpdir.path().join("h2.csv");
    std::fs::write(&h1, "a,b,c,d\n1,2,3,4\n").unwrap();
    std::fs::write(&h2, "a,b,d\n5,6,7\n").unwrap();
    let prog = r#"FILENAME ~ /h2/ {print "[" $FI["c"] "]", $FI["d"], ("c" in FI)}"#;
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .args([*backend_arg, "-icsv", "-H", prog])
            .args([&h1, &h2])
            .assert()
            .stdout("[] 7 0\n");
    }
}

// The header is read after `-v` and BEGIN, so the FS set there applies to it, and a BEGIN-only
// program reads no input at all.
#[test]
fn fi_header_after_begin() {
    let tmpdir = tempdir().unwrap();
    let h = tmpdir.path().join("h.csv");
    std::fs::write(&h, "a,b\n1,2\n").unwrap();
    let cases: &[(&[&str], &str, &str)] = &[
        (&["-v", "FS=,"], r#"{print $FI["b"]}"#, "2\n"),
        (&[], r#"BEGIN{FS=","} {print $FI["b"]}"#, "2\n"),
        (&["-F,"], r#"{print $FI["b"]}"#, "2\n"),
        (&["-F,"], r#"END{print FI["b"], NR}"#, "2 1\n"),
        (
            &["-F,"],
            r#"BEGIN{exit} END{print length(FI), NR}"#,
            "0 0\n",
        ),
    ];
    for backend_arg in BACKEND_ARGS {
        for (args, prog, out) in cases {
            Command::cargo_bin("zawk")
                .unwrap()
                .arg(*backend_arg)
                .arg("-H")
                .args(*args)
                .arg(prog)
                .arg(&h)
                .assert()
                .success()
                .stdout(String::from(*out));
        }
        // Without a main rule or END, stdin is not read: an open stdin does not block.
        for args in [&["-H"][..], &["-i", "csv", "-H"][..]] {
            Command::cargo_bin("zawk")
                .unwrap()
                .arg(*backend_arg)
                .args(args)
                .arg("BEGIN{print 1}")
                .timeout(std::time::Duration::from_secs(10))
                .write_stdin("a,b\n1,2\n")
                .assert()
                .success()
                .stdout("1\n");
        }
    }
}

// A name repeated in the header gets the first free `_1`, `_2`, ... suffix in FI, as for JSON
// and Parquet input, also when the header of every input file is read.
#[test]
fn csv_header_duplicate_names() {
    let tmpdir = tempdir().unwrap();
    let dup = tmpdir.path().join("dup.csv");
    std::fs::write(&dup, "a,a,b,a_1\n1,2,3,4\n").unwrap();
    let prog = r#"{print $FI["a"], $FI["a_1"], $FI["b"], $FI["a_1_1"]}"#;
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .args([*backend_arg, "-icsv", "-H", prog])
            .args([&dup, &dup])
            .assert()
            .stdout("1 2 3 4\n1 2 3 4\n");
    }
}

// Under `-i csv|tsv`, `getline < file` reads CSV/TSV records like the main input: a quoted field
// may span lines. A missing file is still -1.
#[test]
fn getline_file_csv_records() {
    let tmpdir = tempdir().unwrap();
    let a = tmpdir.path().join("a.csv");
    std::fs::write(&a, "id,name\n1,\"multi\nline\"\n2,\"q\"\"x\"\n").unwrap();
    let path = a.to_str().unwrap();
    let prog = format!(
        r#"BEGIN {{ while ((getline line < "{path}") > 0) print "[" line "]";
             close("{path}");
             while ((getline < "{path}") > 0) print NF, $2;
             print (getline x < "{path}.missing") }}"#
    );
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .args([*backend_arg, "-icsv", prog.as_str()])
            .assert()
            .stdout("[id,name]\n[1,\"multi\nline\"]\n[2,\"q\"\"x\"]\n2 name\n2 multi\nline\n2 q\"x\n-1\n");
    }
}

// `getline [var]` may be the left operand of an arithmetic operator, as in gawk: `getline / 2` is
// `(getline) / 2`, not the start of a regex literal.
#[test]
fn getline_arithmetic_operand() {
    let tmpdir = tempdir().unwrap();
    let a = tmpdir.path().join("a.txt");
    std::fs::write(&a, "10\n20\n30\n").unwrap();
    let path = a.to_str().unwrap();
    for (prog, out) in [
        ("{print getline/2}", "0.5\n0\n"),
        ("{n=getline/2;print n}", "0.5\n0\n"),
        ("{print getline x/2, x}", "0.5 20\n0 20\n"),
        ("{print getline*3, getline%2}", "3 1\n"),
        ("{print getline+1, getline-1}", "2 0\n"),
        ("{print getline/2*4+1}", "3\n1\n"),
        ("NR==1{if (getline/2 > 0) print $0}", "20\n"),
        // A unary `-`, `+` or `!` applies to getline, as in gawk.
        ("NR==1{x = -getline; print x, $0}", "-1 20\n"),
        ("NR==1{x = !getline v; print x, v}", "0 20\n"),
        ("NR==1{print -getline * 2 + 1}", "-1\n"),
        ("NR==1{if (-getline == -1) print $0}", "20\n"),
    ] {
        for backend_arg in BACKEND_ARGS {
            Command::cargo_bin("zawk")
                .unwrap()
                .args([*backend_arg, prog, path])
                .assert()
                .success()
                .stdout(out);
        }
    }
}

// `var=value` operands run when the main loop reaches the next input file (or before END), unlike
// `-v`, which runs before BEGIN. A file named like an assignment is still read as a file.
#[test]
fn operand_assignments() {
    let tmpdir = tempdir().unwrap();
    let a = tmpdir.path().join("a.txt");
    let empty = tmpdir.path().join("empty.txt");
    let c = tmpdir.path().join("c.csv");
    std::fs::write(&a, "a1\na2\n").unwrap();
    std::fs::write(&empty, "").unwrap();
    std::fs::write(&c, "x,y\n").unwrap();
    let prog = r#"BEGIN {print "B", v} {print $1, v} END {print "E", v, ARGC, ARGV[3]}"#;
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .args([*backend_arg, prog, "v=1"])
            .args([&a])
            .arg("v=2")
            .args([&empty])
            .args(["v=3", "FS=,"])
            .args([&c, &a])
            .arg("v=4")
            .assert()
            .stdout("B \na1 1\na2 1\nx 3\na1 3\na2 3\nE 4 10 v=2\n");
        // Without file operands, standard input is read after the assignments.
        Command::cargo_bin("zawk")
            .unwrap()
            .args([*backend_arg, "{print $0, v} END {print v}", "v=a\\tb"])
            .write_stdin("in\n")
            .assert()
            .stdout("in a\tb\na\tb\n");
    }
    let named = tmpdir.path().join("k=v");
    std::fs::write(&named, "from-file\n").unwrap();
    Command::cargo_bin("zawk")
        .unwrap()
        .current_dir(tmpdir.path())
        .args(["{print $0, k}", "k=v"])
        .assert()
        .stdout("from-file \n");
}

// A column name missing from the header (a typo, or no -H) reads as "", not as $0, and is
// not added to FI.
#[test]
fn fi_missing_column_is_empty() {
    let prog = r#"{ k = "nmae"; print "[" $FI["nmae"] "]", "[" $FI[k] "]", $FI["age"] + 1, $FI["nmae"] + 1, ($FI["nmae"] < 5); n = 0; for (c in FI) n++; print n }"#;
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .args([*backend_arg, "-icsv", "-H", prog])
            .write_stdin("name,age\nx,1\n")
            .assert()
            .stdout("[] [] 2 1 1\n2\n");
        Command::cargo_bin("zawk")
            .unwrap()
            .args([*backend_arg, r#"{ print "[" $FI["a"] "]" }"#])
            .write_stdin("a,b\n")
            .assert()
            .stdout("[]\n");
    }
}

#[test]
fn file_and_data_arg() {
    let input = r#"Hi"#;
    let prog = r#"{ print; }"#;
    let expected = "Hi\n";

    let tmpdir = tempdir().unwrap();
    let data_fname = tmpdir.path().join("numbers");
    let prog_fname = tmpdir.path().join("prog");
    {
        let mut data_file = File::create(data_fname.clone()).unwrap();
        data_file.write_all(input.as_bytes()).unwrap();
        let mut prog_file = File::create(prog_fname.clone()).unwrap();
        prog_file.write_all(prog.as_bytes()).unwrap();
    }
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .arg("-f")
            .arg(prog_fname.clone())
            .arg(data_fname.clone())
            .assert()
            .stdout(expected);
    }
}

#[test]
fn source_and_program_file() {
    let tmpdir = tempdir().unwrap();
    let lib_fname = tmpdir.path().join("lib.awk");
    let data_fname = tmpdir.path().join("data");
    std::fs::write(&lib_fname, "function f(x) { return x * 2 }\n").unwrap();
    std::fs::write(&data_fname, "a 1\nb 2\n").unwrap();
    for backend_arg in BACKEND_ARGS {
        // `-e` and `-f` are concatenated in command-line order.
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .arg("-f")
            .arg(&lib_fname)
            .arg("-e")
            .arg("{ print f($2) }")
            .arg(&data_fname)
            .assert()
            .stdout("2\n4\n");
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .args(["-e", "BEGIN { x = 1 }", "--source", "BEGIN { print x + 1 }"])
            .assert()
            .stdout("2\n");
    }
}

#[test]
fn include_files() {
    let tmpdir = tempdir().unwrap();
    let dir = tmpdir.path();
    std::fs::create_dir(dir.join("lib")).unwrap();
    // `base` includes `util` back: each file is loaded once, which also ends the cycle.
    std::fs::write(
        dir.join("lib/util.awk"),
        "@include \"base\"\nfunction twice(x) { return 2 * x }\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("lib/base.awk"),
        "@include \"util.awk\"\nfunction inc(x) { return x + 1 }\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("main.awk"),
        "@include \"util.awk\"\nBEGIN { printf \"a\" }\n@include \"util\"  # again\nBEGIN { print twice(inc(3)) }\n",
    )
    .unwrap();
    std::fs::write(dir.join("lib/leaf.awk"), "function leaf() { return 2 }\n").unwrap();
    std::fs::write(
        dir.join("bad.awk"),
        "@include \"util\"\nBEGIN {\n  print 1 +\n}\n",
    )
    .unwrap();
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .current_dir(dir)
            .env("AWKPATH", ".:lib")
            .args([backend_arg, "-f", "main.awk"])
            .assert()
            .stdout("a8\n");
        // `--include` is loaded once too, and keeps the program operand.
        Command::cargo_bin("zawk")
            .unwrap()
            .current_dir(dir)
            .env("AWKPATH", "lib")
            .args([
                backend_arg,
                "--include",
                "util",
                "--include",
                "base.awk",
                "BEGIN { print twice(5) }",
            ])
            .assert()
            .stdout("10\n");
        // A file name with a root is not searched.
        Command::cargo_bin("zawk")
            .unwrap()
            .current_dir(dir)
            .env("AWKPATH", "lib")
            .arg(backend_arg)
            .arg(format!(
                "@include \"{}\"\nBEGIN {{ print inc(1) }}",
                dir.join("lib/base.awk").display()
            ))
            .assert()
            .stdout("2\n");
        // A relative path with a separator is found from the current directory before `AWKPATH`.
        for file in ["lib/leaf.awk", "./lib/leaf", "lib/../lib/leaf.awk"] {
            Command::cargo_bin("zawk")
                .unwrap()
                .current_dir(dir)
                .env("AWKPATH", "/nonexistent")
                .arg(backend_arg)
                .arg(format!("@include \"{}\"\nBEGIN {{ print leaf() }}", file))
                .assert()
                .stdout("2\n");
        }
    }
    // Errors are reported at the line of the file they are in.
    let stderr = |awkpath: Option<&str>, prog: &str, code: i32| {
        let mut cmd = Command::cargo_bin("zawk").unwrap();
        cmd.current_dir(dir).args(["-f", prog]);
        match awkpath {
            Some(p) => cmd.env("AWKPATH", p),
            None => cmd.env_remove("AWKPATH"),
        };
        let out = cmd.assert().code(code).get_output().stderr.clone();
        String::from_utf8(out).unwrap()
    };
    let err = stderr(Some("lib"), "bad.awk", 1);
    assert!(err.contains("syntax error at bad.awk:3:12"), "{}", err);
    // An included file must hold complete rules and functions: a missing `}` is reported at its
    // end, not in the program that includes it.
    std::fs::write(dir.join("open.awk"), "function lf() { return \"lib\"\n").unwrap();
    std::fs::write(
        dir.join("use-open.awk"),
        "@include \"open.awk\"\nBEGIN { print 1 }\n",
    )
    .unwrap();
    let err = stderr(Some("."), "use-open.awk", 1);
    assert!(
        err.contains("syntax error at ./open.awk:1:29: unexpected end of file: missing `}`"),
        "{}",
        err
    );
    std::fs::write(
        dir.join("inside.awk"),
        "BEGIN {\n@include \"lib/base.awk\"\n}\n",
    )
    .unwrap();
    let err = stderr(Some("."), "inside.awk", 1);
    assert!(
        err.contains(
            "syntax error at inside.awk:2:1: unexpected `@include` inside a rule or function"
        ),
        "{}",
        err
    );
    let err = stderr(None, "main.awk", 2);
    assert!(
        err.contains("main.awk:1: can't open source file `util.awk' for reading"),
        "{}",
        err
    );
}

#[test]
fn exec_ends_options() {
    let tmpdir = tempdir().unwrap();
    let prog_fname = tmpdir.path().join("prog.awk");
    std::fs::write(
        &prog_fname,
        "BEGIN { for (i = 1; i < ARGC; i++) print ARGV[i] }\n",
    )
    .unwrap();
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .arg("-E")
            .arg(&prog_fname)
            .args(["-v", "x=1", "--help", "foo"])
            .assert()
            .success()
            .stdout("-v\nx=1\n--help\nfoo\n");
    }
}

#[test]
fn operand_ends_options() {
    // As in POSIX awk, options end at the first operand: the rest go to ARGV even if they start with `-`.
    let prog = "BEGIN { for (i = 1; i < ARGC; i++) print ARGV[i] }";
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .arg(prog)
            .args(["-x", "--help", "-v"])
            .assert()
            .success()
            .stdout("-x\n--help\n-v\n");
    }
    let tmpdir = tempdir().unwrap();
    let prog_fname = tmpdir.path().join("prog.awk");
    std::fs::write(&prog_fname, format!("{prog}\n")).unwrap();
    // With `-f`, the first operand is an input file.
    Command::cargo_bin("zawk")
        .unwrap()
        .arg("-f")
        .arg(&prog_fname)
        .args(["data", "-n", "5"])
        .assert()
        .success()
        .stdout("data\n-n\n5\n");
}

#[test]
fn program_file_version_flag() {
    let tmpdir = tempdir().unwrap();
    let prog_fname = tmpdir.path().join("prog.awk");
    std::fs::write(
        &prog_fname,
        "# @meta version 1.2.3\nBEGIN { print \"x=\" x }\n",
    )
    .unwrap();
    let run = |args: &[&str]| {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg("-f")
            .arg(&prog_fname)
            .args(args)
            .assert()
    };
    run(&["--version"]).success().stdout("1.2.3\n");
    // With `-f`, a trailing `-v` is the assignment option missing its value.
    let out = run(&["-v"]).failure().get_output().stderr.clone();
    assert!(
        String::from_utf8_lossy(&out).contains("a value is required"),
        "{}",
        String::from_utf8_lossy(&out)
    );
    // A trailing `-v` that is the value of a preceding `-v` is an assignment, not a version request.
    run(&["-v", "-v"]).failure();
    // With `-E`, the arguments after the program file are the script's own.
    Command::cargo_bin("zawk")
        .unwrap()
        .arg("-E")
        .arg(&prog_fname)
        .arg("-v")
        .assert()
        .success()
        .stdout("1.2.3\n");
}

#[test]
fn characters_as_bytes() {
    let prog = r#"BEGIN { s = "éa"; print length(s), index(s, "a"), match(s, /a/), length(substr(s, 2)); printf "[%3.1s]\n", "ab" }"#;
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .arg(prog)
            .assert()
            .stdout("2 2 2 1\n[  a]\n");
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .arg("-b")
            .arg(prog)
            .assert()
            .stdout("3 3 3 2\n[  a]\n");
    }
}

#[test]
fn text_functions_follow_char_units() {
    // `left`/`right`/`reverse`/`translate`/`trim` and printf widths count chars as `length()`
    // and `substr()` do: an invalid UTF-8 sequence is one char, and under -b every byte is.
    let prog = r#"BEGIN { s = "éa"; print length(left(s, 1)), (left(s, 1) == substr(s, 1, 1)), length(right(s, 2)), length(reverse(s)), (reverse(reverse(s)) == s), length(translate(s, "\251", "")), (trim("é", "\251") == "\303"), length(trim(" é ")), index(sprintf("%5s", "é\377"), "é"), length(left("é\377a", 2)) }"#;
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .arg(prog)
            .assert()
            .stdout("1 1 2 2 1 2 0 1 4 2\n");
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .arg("-b")
            .arg(prog)
            .assert()
            .stdout("1 1 2 3 1 2 1 2 3 2\n");
    }
}

#[test]
fn split_empty_separator_follows_char_units() {
    // `split(s, a, "")` uses the units of `length()`: an invalid byte is one char and valid
    // chars around it stay whole; under -b every byte is a char.
    let prog = r#"BEGIN { s = "é\377a"; n = split(s, a, ""); m = split(s, b, "", seps); print n, m, length(seps), length(s), (a[1] == "é"), a[n] }"#;
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .arg(prog)
            .assert()
            .stdout("3 3 2 3 1 a\n");
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .arg("-b")
            .arg(prog)
            .assert()
            .stdout("4 4 3 4 0 a\n");
    }
}

#[test]
fn empty_byte_regex_matches_stay_on_utf8_boundaries() {
    assert_both_backends(
        r#"BEGIN { s = "a€"; sub(/(?-u:\B)/, "X", s); print s; print match("a€", /(?-u:\B)/), RSTART, RLENGTH; p = "(?-u:\\B)"; print match("a€", p), RSTART, RLENGTH; print match("a€", p, a), RSTART, RLENGTH }"#,
        "a€X\n3 3 0\n3 3 0\n3 3 0\n",
    );
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .arg("-b")
            .arg(r#"BEGIN { print match("a€", /(?-u:\B)/), RSTART, RLENGTH }"#)
            .assert()
            .stdout("5 5 0\n");
    }
}

#[test]
fn split_and_match_array_values_remain_dynamic_regexes() {
    assert_both_backends(
        r#"BEGIN {
            a["k"];
            split("x,y", a, ",");
            sep = sprintf("%s", ",");
            b["k"];
            split("x,y", b, sep);
            print match("abc", a[1]), ("abc" ~ a[1]), match("abc", b[1]);
            s = "abc";
            sub(a[1], "X", s);
            print s;
            print match("abc", "(b)", m), match("abc", m[1]);
        }"#,
        "0 0 0\nabc\n2 2\n",
    );
}

#[test]
fn eq_ignore_case_agrees_with_ignorecase_compare_under_bytes() {
    // With -b only ASCII letters fold, for eq_ignore_case as for `==` under IGNORECASE.
    let prog = r#"BEGIN { IGNORECASE = 1; print eq_ignore_case("É", "é"), ("É" == "é"), eq_ignore_case("K", "\342\204\252"), ("K" == "\342\204\252"), eq_ignore_case("AbÉ", "aBÉ") }"#;
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .arg(prog)
            .assert()
            .stdout("1 1 1 1 1\n");
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .arg("-b")
            .arg(prog)
            .assert()
            .stdout("0 0 0 0 1\n");
    }
}

#[test]
fn pascal_case_has_no_spaces() {
    let prog = r#"BEGIN { print pascal_case("hello_world"), pascal_case("hello world"), title_case("hello world") }"#;
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .arg(prog)
            .assert()
            .stdout("HelloWorld HelloWorld Hello World\n");
    }
}

#[test]
fn case_conversions_agree_on_acronyms() {
    let prog = r#"BEGIN { s = "HTTPServer"; print camel_case(s), pascal_case(s), snake_case(s), kebab_case(s), camel_case("über straße");
                 print title_case("hello wORLD"), title_case("NASA launch, don't stop") }"#;
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .arg(prog)
            .assert()
            .stdout("httpServer HttpServer http_server http-server überStraße\nHello WORLD NASA Launch Don't Stop\n");
    }
}

/// Runs `prog` with both backends and checks its output.
fn assert_both_backends(prog: &str, expected: &str) {
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .arg(prog)
            .assert()
            .success()
            .stdout(expected.to_string());
    }
}

#[test]
fn nullish_field_assignment_evaluates_index_once() {
    assert_both_backends("BEGIN { i = 1; $(i++) ??= 5; print i }", "2\n");
}

#[test]
fn trailing_line_continuation_is_accepted() {
    assert_both_backends("BEGIN { print 1 } \\\n", "1\n");
}

#[test]
fn print_grouping_continues_after_line_continuation() {
    assert_both_backends("BEGIN { print(1) \\\n+1 }", "2\n");
}

#[test]
fn match_call_pattern_does_not_treat_regex_arrow_as_match_arm() {
    let prog = r#"BEGIN { a[1] = 1 } match("x", /x/) in a { print /=>/ }"#;
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .arg(prog)
            .write_stdin("=>\n")
            .assert()
            .success()
            .stdout("1\n");
    }
}

#[test]
fn normalize_space_cleans_text() {
    assert_both_backends(
        r#"BEGIN { s = "\xef\xbb\xbf  Jackie\xc2\xa0\xc2\xa0Chan\t\xe2\x80\x8b \n"; t = normalize_space(s); print "[" t "]", length(t), normalize_space("") == "", normalize_space(" a  b "), normalize_space("a\xc2\xa0b") == normalize_space("a \xe2\x80\x8bb") }"#,
        "[Jackie Chan] 11 1 a b 1\n",
    );
}

#[test]
fn nfc_normalize_strptime_uuid_extract_timestamp() {
    assert_both_backends(
        r#"BEGIN { s = "cafe\xcc\x81"; print nfc_normalize(s) == "caf\xc3\xa9", length(s), length(nfc_normalize(s)), nfc_normalize("abc") }"#,
        "1 5 4 abc\n",
    );
    assert_both_backends(
        r#"BEGIN { print strptime("01/02/2024", "%m/%d/%Y", "UTC"), strptime("01/02/2024", "%d/%m/%Y", 1), strptime("2024-01-02 08:00", "%Y-%m-%d %H:%M", "Asia/Shanghai"), strptime("02/Jan/2024:08:00:00 +0800", "%d/%b/%Y:%H:%M:%S %z"), strptime("2024-01-02", "%Y-%m-%d") == mktime("2024-01-02"), strptime("2024-01-02", "%d/%m/%Y") }"#,
        "1704153600 1706745600 1704153600 1704153600 1 -1\n",
    );
    assert_both_backends(
        r#"BEGIN { print uuid_extract_timestamp("01ARZ3NDEKTSV4RRFFQ69G5FAV"), uuid_extract_timestamp("1541815603606036480", 1288834974657), uuid_extract_timestamp("c232ab00-9414-11ec-b3c8-9f6bdeced846"); n = systime(); print uuid_extract_timestamp(uuid("v7")) - n <= 1, uuid_extract_timestamp(ulid()) - n <= 1, uuid_extract_timestamp(tsid()) - n <= 1, uuid_extract_timestamp(snowflake()) - n <= 1 }"#,
        "1469922850 1656432460 1645557742\n1 1 1 1\n",
    );
}

#[test]
fn duckdb_string_functions() {
    assert_both_backends(
        r#"BEGIN { print reverse("hello"), reverse("你好世界"), reverse("") "|" }"#,
        "olleh 界世好你 |\n",
    );
    assert_both_backends(
        r#"BEGIN { print "[" ltrim("  ab  ") "]" "[" rtrim("  ab  ") "]", ltrim("xxabxx", "x"), rtrim("xxabxx", "x") }"#,
        "[ab  ][  ab] abxx xxab\n",
    );
    assert_both_backends(
        r#"BEGIN { print replace("a.b.c", ".", "::"), replace("$1 $2", "$", ""), replace("abc", "", "x"), replace("aaa", "aa", "b") }"#,
        "a::b::c 1 2 abc ba\n",
    );
    assert_both_backends(
        r#"BEGIN { print translate("hello", "el", "ip"), translate("12345", "143", "ax"), translate("你好", "好", "们") }"#,
        "hippo a2x5 你们\n",
    );
    assert_both_backends(
        r#"BEGIN { n = 2; print left("hello", n), right("hello", 2), left("hello", -2), right("hello", -2), left("hi", 9), right("你好世界", "2") }"#,
        "he lo hel llo hi 世界\n",
    );
    assert_both_backends(
        r#"BEGIN { print chr(65), chr(20320), "[" chr(-1) "]", ord("A"), ord("你好"), ord("") }"#,
        "A 你 [] 65 20320 0\n",
    );
    assert_both_backends(
        r#"BEGIN { print path_join("a", "b", "c.txt"), path_join("/tmp/", "x"), path_join("a", "/abs"), path_join("only"), path_join("a", "", "b") }"#,
        "a/b/c.txt /tmp/x /abs only a/b\n",
    );
}

#[test]
fn duckdb_math_functions() {
    assert_both_backends(
        r#"BEGIN { printf "%.4f %.4f %.4f %.6f\n", tan(1), asin(1), acos(0), pi(); print sign(-3.5), sign(0), sign(7), sign("2") }"#,
        "1.5574 1.5708 1.5708 3.141593\n-1 0 1 1\n",
    );
}

#[test]
fn argmax_and_argmin() {
    assert_both_backends(
        r#"BEGIN { a["x"] = 3; a["y"] = 9; a["z"] = 1; a["w"] = 9; print _argmax(a), _argmin(a), "[" _argmax(e) "]"; split("5 1 8", s); print _argmax(s), _argmin(s); f[1] = 1.5; f[2] = -2.5; print _argmax(f), _argmin(f) }"#,
        "w z []\n3 2\n1 2\n",
    );
}

#[test]
fn bar_draws_blocks() {
    assert_both_backends(
        r#"BEGIN { print "[" bar(5, 0, 10, 10) "]", "[" bar(20, 0, 10, 4) "]", "[" bar(0.5, 0, 8, 8) "]", length(bar(1, 0, 2)), "[" bar(1, 1, 1) "]" }"#,
        "[█████     ] [████] [▌       ] 80 []\n",
    );
}

#[test]
fn systime_ms_is_milliseconds() {
    assert_both_backends(
        r#"BEGIN { ms = systime_ms(); s = systime(); print (ms >= s * 1000 - 1000 && ms <= s * 1000 + 2000) }"#,
        "1\n",
    );
}

#[test]
fn strftime_time_zones() {
    assert_both_backends(
        r#"BEGIN { tz = "America/New_York"; print strftime("%Y-%m-%d %H:%M %Z", 0, "Asia/Shanghai"), strftime("%H:%M %Z", 1621530000, tz), strftime("%H:%M %Z", 0, 1), strftime("%H:%M", 0, "yes"), strftime("%H:%M", 0, "UTC") }"#,
        // a utc flag formats with gmtime, whose zone name is the C library's: "GMT" in glibc
        // (as in gawk on Linux), "UTC" in BSD/macOS
        if cfg!(target_env = "gnu") {
            "1970-01-01 08:00 CST 13:00 EDT 00:00 GMT 00:00 00:00\n"
        } else {
            "1970-01-01 08:00 CST 13:00 EDT 00:00 UTC 00:00 00:00\n"
        },
    );
}

#[test]
fn eq_ignore_case_compares_without_case() {
    let prog = r#"BEGIN { print eq_ignore_case("", ""), eq_ignore_case("", "a"), eq_ignore_case("Hello", "hELLO"), eq_ignore_case("CAFÉ", "café"), eq_ignore_case("Hello世界", "hello世界"), eq_ignore_case("cafe", "café"), eq_ignore_case("K", "k"), eq_ignore_case(10, "10") }"#;
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .arg(prog)
            .assert()
            .stdout("1 0 1 1 1 0 1 1\n");
    }
}

#[test]
fn empty_prefix_and_substring_match() {
    let prog = r#"BEGIN { print starts_with("abc", ""), ends_with("abc", ""), contains("abc", ""), contains("", ""), starts_with("", "a"), contains("abc", "d") }"#;
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .arg(prog)
            .assert()
            .stdout("1 1 1 1 0 0\n");
    }
}

#[test]
fn seq_like_seq_command() {
    let prog = r#"BEGIN { print _join(seq(5), ","), _join(seq(2, 4), ","), _join(seq(3, -1, 1), ","), _join(seq(1, -0.5, 0), ","), length(seq(0)), length(seq(1, -1, 2)) }"#;
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .arg(prog)
            .assert()
            .stdout("1,2,3,4,5 2,3,4 3,2,1 1,0.5,0 0 0\n");
    }
}

#[test]
fn split_for_in_dynamic_column() {
    let input = "alpha beta gamma\n";
    let expected = "alpha\nbeta\ngamma\n";
    let programs = [
        r#"{ split($0, a); for (k in a) print $k }"#,
        r#"BEGIN { a = words("alpha beta gamma") } { for (k in a) print $k }"#,
        r#"BEGIN { a = lines("alpha\nbeta\ngamma") } { for (k in a) print $k }"#,
        r#"BEGIN { a = seq(3) } { for (k in a) print $k }"#,
    ];
    for backend_arg in BACKEND_ARGS {
        for prog in programs {
            let output = Command::cargo_bin("zawk")
                .unwrap()
                .arg(*backend_arg)
                .arg(prog)
                .write_stdin(input)
                .output()
                .unwrap();
            assert!(output.status.success());
            unordered_output_equals(expected.as_bytes(), &output.stdout);
        }
    }
}

#[test]
fn isnum_matches_strnum_conversion() {
    // `isnum(x)` holds exactly when `x + 0` takes the value `x` spells: a bare "inf"/"nan" is 0.
    let prog = r#"BEGIN { print isnum("inf"), isnum("nan"), isnum("-inf"), isnum("+nan"), isnum(" 0x11 "), isnum("1e5"), isnum("1e"), "inf" + 0 }"#;
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .arg(prog)
            .assert()
            .stdout("0 0 1 1 1 1 0 0\n");
    }
}

#[test]
fn posix_disables_sugar_syntax() {
    Command::cargo_bin("zawk")
        .unwrap()
        .arg("$2,$1")
        .write_stdin("x y\n")
        .assert()
        .stdout("y x\n");
    // As a POSIX program, `$2,$1` is a range pattern.
    Command::cargo_bin("zawk")
        .unwrap()
        .args(["--posix", "$2,$1"])
        .write_stdin("x y\n")
        .assert()
        .stdout("x y\n");
}

#[test]
fn multiple_files() {
    let input = r#"Item,Count
carrots,2
potato chips,3
custard,1"#;
    let expected = r#"Item,Count
carrots,2
potato chips,3
custard,1
file 1
file 2 3
"#;

    let tmpdir = tempdir().unwrap();
    let data_fname = tmpdir.path().join("numbers");
    let prog1 = tmpdir.path().join("p1");
    let prog2 = tmpdir.path().join("p2");
    for (fname, data) in &[
        (&data_fname, input),
        (
            &prog1,
            r#"function max_of(x, y) { return x<y?y:x; } BEGIN { FS = ","; } { print; } END { print "file 1"; } "#,
        ),
        (
            &prog2,
            r#"{ x = max_of(int($2), x); } END { print "file 2", x; }"#,
        ),
    ] {
        let mut file = File::create(fname).unwrap();
        file.write_all(data.as_bytes()).unwrap();
    }
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(String::from(*backend_arg))
            .arg(format!("-f{}", fname_to_string(&prog1)))
            .arg(format!("-f{}", fname_to_string(&prog2)))
            .arg(fname_to_string(&data_fname))
            .assert()
            .stdout(expected);
    }
}

mod v_args {
    //! Tests for v args.
    use super::*;

    #[test]
    fn simple() {
        let expected = "1\n";
        let prog: String = r#"BEGIN {print x;}"#.into();
        for backend_arg in BACKEND_ARGS {
            Command::cargo_bin("zawk")
                .unwrap()
                .arg(String::from(*backend_arg))
                .arg(String::from("-vx=1"))
                .arg(prog.clone())
                .assert()
                .stdout(expected);
        }
    }

    #[test]
    fn ident_v_arg() {
        let expected = "var-with-dash\n";
        let prog: String = r#"BEGIN {print x;}"#.into();
        for backend_arg in BACKEND_ARGS {
            Command::cargo_bin("zawk")
                .unwrap()
                .arg(String::from(*backend_arg))
                .arg(String::from("-vx=var-with-dash"))
                .arg(prog.clone())
                .assert()
                .stdout(expected);
        }
    }

    #[test]
    fn ident_v_arg_escape() {
        let expected = "var-with\n-dash 1+1\n";
        let prog: String = r#"BEGIN {print x, y;}"#.into();
        for backend_arg in BACKEND_ARGS {
            Command::cargo_bin("zawk")
                .unwrap()
                .arg(String::from(*backend_arg))
                .arg(String::from("-vx=var-with\\n-dash"))
                .arg(String::from("-vy=1+1"))
                .arg(prog.clone())
                .assert()
                .stdout(expected);
        }
    }
}

#[test]
fn mixed_map() {
    let expected = "hi 0 5\n1 1 3\n";
    let prog: String = r#"BEGIN {
m[1]=2
m["1"]++
m["hi"]=5
for (k in m) {
    print k,k+0,  m[k]
}}"#
    .into();
    for backend_arg in BACKEND_ARGS {
        let output = Command::cargo_bin("zawk")
            .unwrap()
            .arg(String::from(*backend_arg))
            .arg(prog.clone())
            .output()
            .unwrap()
            .stdout;
        unordered_output_equals(expected.as_bytes(), &output[..]);
    }
}

#[test]
fn iter_across_functions() {
    let input = ",,3,,4\n,,3,,6\n,,4,,5";
    let expected = "3 62\n4 30\n";

    let tmpdir = tempdir().unwrap();
    let data_fname = tmpdir.path().join("numbers");
    {
        let mut file = File::create(data_fname.clone()).unwrap();
        file.write_all(input.as_bytes()).unwrap();
    }
    let prog: String = r#"function update(h, k, v) {
            h[k] += v*v+v;
        }
        BEGIN {FS=",";}
        { update(h,$3,$5) }
        END {for (k in h) { print k, h[k]; }}"#
        .into();
    for backend_arg in BACKEND_ARGS {
        let output = Command::cargo_bin("zawk")
            .unwrap()
            .arg(String::from(*backend_arg))
            .arg(prog.clone())
            .arg(fname_to_string(&data_fname))
            .output()
            .unwrap()
            .stdout;
        unordered_output_equals(expected.as_bytes(), &output[..]);
    }
}

#[test]
fn simple_rc() {
    let expected = "hi\n";
    for (prog, rc) in [
        (r#"BEGIN { print "hi"; exit(0); print "there"; }"#, 0),
        (r#"BEGIN { print "hi"; exit 0; print "there"; }"#, 0),
        (r#"BEGIN { print "hi"; exit; print "there"; }"#, 0),
        (r#"BEGIN { print "hi"; exit(1); print "there"; }"#, 1),
        (r#"BEGIN { print "hi"; exit 1; print "there"; }"#, 1),
        (r#"BEGIN { print "hi"; exit(4); print "there"; }"#, 4),
        (r#"BEGIN { print "hi"; exit 4; print "there"; }"#, 4),
    ] {
        for backend_arg in BACKEND_ARGS {
            Command::cargo_bin("zawk")
                .unwrap()
                .arg(String::from(*backend_arg))
                .arg(String::from(prog))
                .assert()
                .stdout(expected)
                .code(rc);
        }
    }
}

#[test]
fn trivial_parallel_rc() {
    let expected = "hi\n";
    for (prog, rc) in [
        (r#"BEGIN { print "hi"; exit 0; print "there"; }"#, 0),
        (r#"END { print "hi"; exit 1; print "there"; }"#, 1),
    ] {
        for backend_arg in BACKEND_ARGS {
            Command::cargo_bin("zawk")
                .unwrap()
                .arg(String::from(*backend_arg))
                .arg(String::from(prog))
                .arg("-pr")
                .assert()
                .stdout(expected)
                .code(rc);
        }
    }
}

#[test]
fn multi_rc() {
    let mut text = String::default();
    for _ in 0..50_000 {
        text.push_str("x\n");
    }
    let (dir, data) = file_from_string("inputs", &text);
    let out = dir.path().join("out");
    let prog = format!(
        "BEGIN {{ print \"should flush\" > \"{}\"; }} PID == 2 && NR == 100 {{ print \"hi\"; exit 2; }} PREPARE {{ m[PID] = NR; }} END {{ for (k in m) print k, m[k]; }}",
        fname_to_string(&out),
    );
    eprintln!("data={:?}", data);
    for backend_arg in BACKEND_ARGS {
        // `exit 2` stops the workers, then END runs (on what the workers aggregated) before the
        // program exits with 2.
        let res = Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .arg("-pf")
            .arg("-j2")
            .arg(&prog)
            .arg(fname_to_string(&data))
            .arg(fname_to_string(&data))
            .arg(fname_to_string(&data))
            .arg(fname_to_string(&data))
            .output()
            .unwrap();
        assert_eq!(res.status.code(), Some(2));
        let stdout = String::from_utf8(res.stdout).unwrap();
        assert!(stdout.starts_with("hi\n"), "{}", stdout);
        assert!(!stdout.contains("\n2 "), "{}", stdout);
        assert_eq!(read_to_string(&out).unwrap(), "should flush\n");
    }
}

#[test]
fn nested_loops() {
    let expected = "0 0\n0 1\n0 2\n1 0\n1 1\n1 2\n2 0\n2 1\n2 2\n";
    let prog: String =
        "BEGIN { m[0]=0; m[1]=1; m[2]=2; for (i in m) for (j in m) print i,j; }".into();
    for backend_arg in BACKEND_ARGS {
        let output = Command::cargo_bin("zawk")
            .unwrap()
            .arg(String::from(*backend_arg))
            .arg(prog.clone())
            .output()
            .unwrap()
            .stdout;
        unordered_output_equals(expected.as_bytes(), &output[..]);
    }
}

#[test]
fn for_loops_with_continue_and_update_statement() {
    let expected = "0 0\n0 1\n0 3\n0 4\n0 5\n2 0\n2 1\n2 3\n2 4\n2 5\n3 0\n3 1\n3 3\n3 4\n3 5\n4 0\n4 1\n4 3\n4 4\n4 5\n";
    let prog: String =
        "BEGIN { for (i = 0; i < 5; i++) { if (i == 1) { continue; } for (j = -1; j < 5;) { j += 1; if (j == 2) { continue; } print i,j; } } }".into();
    for backend_arg in BACKEND_ARGS {
        let output = Command::cargo_bin("zawk")
            .unwrap()
            .arg(String::from(*backend_arg))
            .arg(prog.clone())
            .output()
            .unwrap()
            .stdout;
        unordered_output_equals(expected.as_bytes(), &output[..]);
    }
}

#[test]
fn for_loop_update_with_control_flow() {
    // An update that splits basic blocks must still jump back to the loop header.
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .args([
                *backend_arg,
                "BEGIN { for (i = 0; i < 3; i++ || j++) print i; print \"done\", j }",
            ])
            .timeout(std::time::Duration::from_secs(10))
            .assert()
            .success()
            .stdout("0\n1\n2\ndone 1\n");
        Command::cargo_bin("zawk")
            .unwrap()
            .args([
                *backend_arg,
                "{ for (i = 1; i <= NF; i += (i < 2 ? 1 : 2)) print NR, i, $i } END { print \"end\", NR }",
            ])
            .timeout(std::time::Duration::from_secs(10))
            .write_stdin("a b c d e\nf g h\n")
            .assert()
            .success()
            .stdout("1 1 a\n1 2 b\n1 4 d\n2 1 f\n2 2 g\nend 2\n");
        // `continue` still runs the update, here `&&` and `??`.
        Command::cargo_bin("zawk")
            .unwrap()
            .args([
                *backend_arg,
                "BEGIN { for (i = 0; i < 4; i++ && k++) { if (i == 1) continue; print i, k ?? 0 } print \"done\", k }",
            ])
            .timeout(std::time::Duration::from_secs(10))
            .assert()
            .success()
            .stdout("0 0\n2 1\n3 2\ndone 3\n");
    }
}

#[test]
fn dont_reorder_files_with_f() {
    let expected = "1 1\n2 2\n3 3\n";
    let prog = "NR == FNR { print NR, FNR}";
    let test_data_1 = "1\n2\n3\n";
    let test_data_2 = "1\n2\n3\n4\n5\n";
    let tmp = tempdir().unwrap();
    let prog_file = tmp.path().join("prog");
    let f1 = tmp.path().join("f1");
    let f2 = tmp.path().join("f2");
    File::create(f1.clone())
        .unwrap()
        .write_all(test_data_1.as_bytes())
        .unwrap();
    File::create(f2.clone())
        .unwrap()
        .write_all(test_data_2.as_bytes())
        .unwrap();
    File::create(prog_file.clone())
        .unwrap()
        .write_all(prog.as_bytes())
        .unwrap();
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(String::from(*backend_arg))
            .arg(format!("-f{}", fname_to_string(&prog_file)))
            .arg(fname_to_string(&f1))
            .arg(fname_to_string(&f2))
            .assert()
            .stdout(String::from(expected));
    }
}

fn fname_to_string(path: &std::path::Path) -> String {
    path.to_owned().into_os_string().into_string().unwrap()
}

fn file_from_string(
    name: impl AsRef<str>,
    s: impl AsRef<str>,
) -> (tempfile::TempDir, std::path::PathBuf) {
    let tmp = tempdir().unwrap();
    let file = tmp.path().join(name.as_ref());
    File::create(file.clone())
        .unwrap()
        .write_all(s.as_ref().as_bytes())
        .unwrap();
    (tmp, file)
}

#[test]
fn non_utf8_input_does_not_panic() {
    // "caf" + Latin-1 'é' (0xE9): invalid UTF-8 must not abort the process
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(String::from(*backend_arg))
            .arg(String::from(
                r#"{ print length($0), length(digest("md5", $0)), substr($0, 1, 3) }"#,
            ))
            .write_stdin(&b"caf\xe9\n"[..])
            .assert()
            .success()
            .stdout(String::from("4 32 caf\n"));
    }
}

#[test]
fn exit_runs_end_block() {
    // (program, expected stdout, expected exit code), compared with gawk
    let cases: &[(&str, &str, i32)] = &[
        (r#"{exit 2} END{print "end", NR}"#, "end 1\n", 2),
        (r#"BEGIN{exit 3} END{print "end", NR}"#, "end 0\n", 3),
        (r#"NR==2{exit} {s+=$1} END{print "sum", s}"#, "sum 1\n", 0),
        (r#"{exit 1; print "dead"} END{print "e"}"#, "e\n", 1),
        // `exit` without code in END keeps the earlier code, `exit code` in END exits at once
        (r#"{exit 4} END{print "end"; exit}"#, "end\n", 4),
        (
            r#"{exit 4} END{print "end"; exit 5; print "no"}"#,
            "end\n",
            5,
        ),
        // `exit` inside (nested) user defined functions
        (
            r#"function f(x){ if (x==2) exit 7; return x*10 } {print f($1)} END{print "end", NR}"#,
            "10\nend 2\n",
            7,
        ),
        (
            r#"function g(){ exit 9 } function f(){ g(); print "no" } {f()} END{print "end"}"#,
            "end\n",
            9,
        ),
        (
            r#"function f(){ exit 6 } END{print "in end"; f(); print "no"}"#,
            "in end\n",
            6,
        ),
        // without END block
        (r#"{print; exit 2}"#, "1\n", 2),
    ];
    for (prog, expected, code) in cases {
        for backend_arg in BACKEND_ARGS {
            Command::cargo_bin("zawk")
                .unwrap()
                .arg(String::from(*backend_arg))
                .arg(String::from(*prog))
                .write_stdin("1\n2\n3\n")
                .assert()
                .code(*code)
                .stdout(String::from(*expected));
        }
    }
}

#[test]
fn assert_exits_with_message() {
    // (program, expected stdout, expected stderr, expected exit code)
    let cases: &[(&str, &str, &str, i32)] = &[
        // a failed assert exits at once, without running END
        (
            r#"{ assert($1 < 3, "line " NR ": too big"); print } END{print "end"}"#,
            "1\n2\n",
            "line 3: too big\n  --> line 1, column 3\n",
            2,
        ),
        (
            r#"function f(x) { assert(x < 2, "f " x); return x } { print f($1) } END{print "end"}"#,
            "1\n",
            "f 2\n  --> line 1, column 17\n",
            2,
        ),
        (
            r#"BEGIN { assert(0, "begin") } END{print "end"}"#,
            "",
            "begin\n  --> line 1, column 9\n",
            2,
        ),
        (
            r#"END { assert(0, "end"); print "after" }"#,
            "",
            "end\n  --> line 1, column 7\n",
            2,
        ),
        (
            r#"{ assert(NF == 1, f"bad {NR}") } END{print "end"}"#,
            "end\n",
            "",
            0,
        ),
        // the condition is tested as by `if`: a regex matches $0
        (
            r#"{ assert(/[12]/, "no match at " NR); print }"#,
            "1\n2\n",
            "no match at 3\n  --> line 1, column 3\n",
            2,
        ),
    ];
    for (prog, out, err, code) in cases {
        for backend_arg in BACKEND_ARGS {
            Command::cargo_bin("zawk")
                .unwrap()
                .arg(String::from(*backend_arg))
                .arg(String::from(*prog))
                .write_stdin("1\n2\n3\n")
                .assert()
                .code(*code)
                .stdout(String::from(*out))
                .stderr(String::from(*err));
        }
    }
    for prog in [
        "BEGIN { assert() }",
        "BEGIN { assert(1, 2, 3) }",
        "function assert(c, m) { } BEGIN { }",
        "BEGIN { assert_eq(1) }",
        "BEGIN { assert_eq(1, 2, 3, 4) }",
        "function assert_eq(a, b) { } BEGIN { }",
    ] {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(prog)
            .assert()
            .code(1);
    }
}

#[test]
fn foreach_key_value() {
    // (program, expected stdout); output is sorted where the iteration order is not fixed
    let cases: &[(&str, &str)] = &[
        (
            r#"{ c[$1] += $2 } END { for (k, v in c) print k, v | "sort" }"#,
            "a 4\nb 2\n",
        ),
        (
            r#"END { n = split("x y z", a); for (i, x in a) s[i] = x; print s[1] s[2] s[3] }"#,
            "xyz\n",
        ),
        (
            r#"END { c["p"] = 1; for (k, v in c) { if (v) continue; print "no" } print k, v }"#,
            "p 1\n",
        ),
        (
            r#"function sum(arr,   k, v, s) { for (k, v in arr) s += v; return s } { c[NR] = $2 } END { print sum(c) "|" k v "|" }"#,
            "6||\n",
        ),
    ];
    for (prog, out) in cases {
        for backend_arg in BACKEND_ARGS {
            Command::cargo_bin("zawk")
                .unwrap()
                .arg(String::from(*backend_arg))
                .arg(String::from(*prog))
                .write_stdin("a 1\nb 2\na 3\n")
                .assert()
                .success()
                .stdout(String::from(*out));
        }
    }
    let errors = [
        "function f() { local a[]; return a } BEGIN { for (k, v in f()) print k }",
        "BEGIN { for (k, k in a) print k }",
    ];
    for prog in errors {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(prog)
            .assert()
            .code(1);
    }
}

#[test]
fn for_range() {
    // (program, expected stdout)
    let cases: &[(&str, &str)] = &[
        (
            r#"BEGIN { for (i in 1..4) printf "%d ", i; print "" }"#,
            "1 2 3 \n",
        ),
        (
            r#"BEGIN { for (i in 1..=4) printf "%d ", i; print "" }"#,
            "1 2 3 4 \n",
        ),
        (
            r#"BEGIN { for (i in -3..0) printf "%d ", i; for (i in -12..=-10) printf "%d ", i; print "" }"#,
            "-3 -2 -1 -12 -11 -10 \n",
        ),
        (
            r#"BEGIN { for (i in 3..1) print "no"; for (i in 2..2) print "no"; for (i in 2..=2) print i }"#,
            "2\n",
        ),
        // Bounds are strnums truncated to integers.
        (
            r#"BEGIN { for (i in 2.9..=4.7) printf "%d ", i; for (i in "2x".."4") printf "%d ", i; print "" }"#,
            "2 3 4 2 3 \n",
        ),
        (
            r#"NR == 1 { for (i in 1..=NF) printf "%s|", $i; for (i in $2..$3) printf "%d ", i; print "" }"#,
            "a|1|3|1 2 \n",
        ),
        // The end is evaluated once, and assigning the loop variable does not change the iterations.
        (
            r#"END { n = 3; for (i in 1..=n++) printf "%d ", i; print n }"#,
            "1 2 3 4\n",
        ),
        (
            r#"END { for (i in 1..=9) { if (i % 2) continue; if (i > 6) break; i = i * 10; printf "%d ", i } print i }"#,
            "20 40 60 8\n",
        ),
        (
            r#"function sum(n,   i, s) { for (i in 1..=n) s += i; return s } END { print sum(100) }"#,
            "5050\n",
        ),
        (
            r#"END { for (i in 1..=3) for (j in i..=3) printf "%d%d ", i, j; print "" }"#,
            "11 12 13 22 23 33 \n",
        ),
        (r#"END { print 1. "x", 1.5 }"#, "1x 1.5\n"),
        // Outside a `for (i in ...)` header `..` is not an operator: `1..3` is `1.` `.3`, as in POSIX awk.
        (
            r#"END { print 1..3; x = 2..5; print x; for (i in a) print 1..2 }"#,
            "10.3\n20.5\n",
        ),
        (
            r#"END { for (i in length("ab")..=4) printf "%d ", i; print 1..2 }"#,
            "2 3 4 10.2\n",
        ),
        // An inclusive end of INT64_MAX stops without overflowing the counter.
        (
            r#"END { for (i in 9223372036854775807..=9223372036854775807) { if (++c > 3) break; continue } print c }"#,
            "1\n",
        ),
    ];
    for (prog, out) in cases {
        for backend_arg in BACKEND_ARGS {
            Command::cargo_bin("zawk")
                .unwrap()
                .arg(String::from(*backend_arg))
                .arg(String::from(*prog))
                .write_stdin("a 1 3\nb 2\n")
                .assert()
                .success()
                .stdout(String::from(*out));
        }
    }
    Command::cargo_bin("zawk")
        .unwrap()
        .arg("BEGIN { for (ARGV in 1..3) print }")
        .assert()
        .code(1);
}

#[test]
fn not_in_operator() {
    // (program, expected stdout)
    let cases: &[(&str, &str)] = &[
        (r#"$1 !in seen { seen[$1]; print $2 }"#, "1\n2\n"),
        (
            r#"{ a[$1, $2] } END { print ((("a", 1) !in a)) ((("a", 2) !in a)) }"#,
            "01\n",
        ),
        (
            r#"END { a["x"]; print "x" !in a, "y" !in a, !("y" !in a) }"#,
            "0 1 0\n",
        ),
        (
            r#"END { inside = 1; index_ = 2; print !inside, !index("ab", "b") }"#,
            "0 0\n",
        ),
        (r#"END { a[1]; if (2 !in a && 1 in a) print "ok" }"#, "ok\n"),
    ];
    for (prog, out) in cases {
        for backend_arg in BACKEND_ARGS {
            Command::cargo_bin("zawk")
                .unwrap()
                .arg(String::from(*backend_arg))
                .arg(String::from(*prog))
                .write_stdin("a 1\nb 2\na 3\n")
                .assert()
                .success()
                .stdout(String::from(*out));
        }
    }
}

#[test]
fn negative_field_index() {
    // (program, expected stdout)
    let cases: &[(&str, &str)] = &[
        (r#"{ print $(-1), $(-2), $(-3) }"#, "c b a\ny x \n"),
        (r#"{ print "[" $(-4) "]" }"#, "[]\n[]\n"),
        (r#"{ $(-1) = "z"; print; print NF }"#, "a b z\n3\nx z\n2\n"),
    ];
    for (prog, out) in cases {
        for backend_arg in BACKEND_ARGS {
            Command::cargo_bin("zawk")
                .unwrap()
                .arg(String::from(*backend_arg))
                .arg(String::from(*prog))
                .write_stdin("a b c\nx y\n")
                .assert()
                .success()
                .stdout(String::from(*out));
        }
    }
    // Only a literal negative index counts from the end: a computed one is an error, as in gawk,
    // instead of silently reading another field (`$(NF-2)` on a one-field record).
    for prog in [
        r#"{ print $(NF-2) }"#,
        r#"{ k = 1; print $(-k) }"#,
        r#"{ $(NF-3) = "z" }"#,
    ] {
        for backend_arg in BACKEND_ARGS {
            let out = Command::cargo_bin("zawk")
                .unwrap()
                .arg(String::from(*backend_arg))
                .arg(prog)
                .write_stdin("a\n")
                .assert()
                .failure()
                .get_output()
                .stderr
                .clone();
            let err = String::from_utf8_lossy(&out);
            assert!(
                err.contains("attempt to access field -"),
                "{}: {}",
                prog,
                err
            );
        }
    }
}

#[test]
fn redirect_truncates_existing_file() {
    for backend_arg in BACKEND_ARGS {
        let tmp = tempdir().unwrap();
        let out = tmp.path().join("out.txt");
        let out_s = out.to_str().unwrap().to_string();

        // `>` truncates on first open; later writes to the open handle append.
        std::fs::write(&out, "xxxxxxxx\nyyyy\n").unwrap();
        let prog = format!(r#"BEGIN {{ print "a" > "{0}"; print "b" > "{0}" }}"#, out_s);
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(String::from(*backend_arg))
            .arg(prog)
            .assert()
            .success();
        assert_eq!(read_to_string(&out).unwrap(), "a\nb\n");

        // `>` after close() truncates again; `>>` appends.
        let prog = format!(
            r#"BEGIN {{ print "c" > "{0}"; close("{0}"); print "d" > "{0}"; close("{0}"); print "e" >> "{0}" }}"#,
            out_s
        );
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(String::from(*backend_arg))
            .arg(prog)
            .assert()
            .success();
        assert_eq!(read_to_string(&out).unwrap(), "d\ne\n");

        // --out-file truncates as well.
        std::fs::write(&out, "xxxxxxxx\nyyyy\n").unwrap();
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(String::from(*backend_arg))
            .arg(format!("--out-file={}", out_s))
            .arg(String::from(r#"BEGIN { print "z" }"#))
            .assert()
            .success();
        assert_eq!(read_to_string(&out).unwrap(), "z\n");
    }
}

#[test]
fn mod_by_zero_is_fatal() {
    // Integer and floating-point `%` by zero halt with an error instead of crashing.
    let progs = [
        r#"BEGIN { x = 0; print 1 % x }"#,
        r#"BEGIN { x = 0; print 1.5 % x }"#,
        r#"BEGIN { y = 5; y %= 0; print y }"#,
    ];
    for backend_arg in BACKEND_ARGS {
        for prog in progs {
            let output = Command::cargo_bin("zawk")
                .unwrap()
                .arg(String::from(*backend_arg))
                .arg(String::from(prog))
                .output()
                .unwrap();
            assert_eq!(output.status.code(), Some(2), "{} {}", backend_arg, prog);
            assert!(output.stdout.is_empty());
            assert!(
                String::from_utf8_lossy(&output.stderr)
                    .contains("division by zero attempted in `%'"),
                "{} {}: {}",
                backend_arg,
                prog,
                String::from_utf8_lossy(&output.stderr)
            );
        }
        // i64::MIN % -1 overflows but is well-defined in awk.
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(String::from(*backend_arg))
            .arg(String::from(
                r#"BEGIN { x = -9223372036854775807 - 1; y = -1; print x % y, 7 % 3, -7 % 3 }"#,
            ))
            .assert()
            .success()
            .stdout(String::from("0 1 -1\n"));
    }
}

#[test]
fn integer_overflow() {
    for backend_arg in BACKEND_ARGS {
        // Integer literals beyond 2^53 are floats, and sums of two non-constant values are
        // computed in floating point, so they neither wrap around nor halt (as in gawk).
        for (prog, expected) in [
            (
                r#"BEGIN { x = 9223372036854775807; print x + 1 }"#,
                "9223372036854775808\n",
            ),
            (
                r#"BEGIN { x = -9223372036854775807; print x - 2 }"#,
                "-9223372036854775808\n",
            ),
            (
                r#"BEGIN { a = 0; b = 1; for (i = 0; i < 100; i++) { c = a + b; a = b; b = c }
                           x = 1; for (i = 0; i < 70; i++) x += x
                           m[1] = 1; for (i = 0; i < 70; i++) m[1] += m[1]
                           print b, x, m[1], i + 1 }"#,
                "573147844013817200640 1180591620717411303424 1180591620717411303424 71\n",
            ),
        ] {
            Command::cargo_bin("zawk")
                .unwrap()
                .arg(String::from(*backend_arg))
                .arg(String::from(prog))
                .assert()
                .success()
                .stdout(String::from(expected));
        }
        // Products are computed in floating point, so they do not wrap around.
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(String::from(*backend_arg))
            .arg(String::from(
                r#"BEGIN { y = 3037000500; f = 1; for (i = 1; i <= 25; i++) f *= i;
                           print (y * y > 9.2e18), (f > 1.5e25 && f < 1.6e25), 6 * 7 }"#,
            ))
            .assert()
            .success()
            .stdout(String::from("1 1 42\n"));
    }
}

#[test]
fn integer_overflow_halts_before_wrapped_value_is_used() {
    // `x + C` with an integer `x` and constant `C` is integer arithmetic, and overflow is fatal.
    // The cranelift backend checks several operations at once (before the next side effect), so
    // the wrapped-around value must never reach the comparison's branch or `print`.
    for backend_arg in BACKEND_ARGS {
        let out = Command::cargo_bin("zawk")
            .unwrap()
            .arg(String::from(*backend_arg))
            .arg(String::from(
                r#"BEGIN { x = 9007199254740992; n = 0
                           while (1) { n++; x = x + 9007199254740992 + 9007199254740992; z = x + 1
                                       if (z < 0) { print "wrapped"; exit } }
                           print "unreachable" }
                   END { print "end", n }"#,
            ))
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{backend_arg}");
        assert_eq!(String::from_utf8_lossy(&out.stdout), "", "{backend_arg}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("integer overflow"),
            "{backend_arg}: {stderr}"
        );
    }
}

#[test]
fn sum_of_int_array_overflow_is_fatal() {
    // `_sum` of an int array reports the same integer overflow error as `+` instead of wrapping.
    for backend_arg in BACKEND_ARGS {
        let out = Command::cargo_bin("zawk")
            .unwrap()
            .arg(String::from(*backend_arg))
            .arg(String::from(
                r#"BEGIN { a[1] = hex("7fffffffffffffff"); a[2] = 1; print _sum(a) }"#,
            ))
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{backend_arg}");
        assert_eq!(String::from_utf8_lossy(&out.stdout), "", "{backend_arg}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("integer overflow"),
            "{backend_arg}: {stderr}"
        );
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(String::from(*backend_arg))
            .arg(String::from(
                r#"BEGIN { a[1] = hex("7ffffffffffffffe"); a[2] = 1; a[3] = -5; print _sum(a) }"#,
            ))
            .assert()
            .stdout(String::from("9223372036854775802\n"));
    }
}

#[test]
fn neg_int_min_overflow_is_fatal() {
    for backend_arg in BACKEND_ARGS {
        let out = Command::cargo_bin("zawk")
            .unwrap()
            .arg(String::from(*backend_arg))
            .arg(String::from(
                r#"BEGIN { x = hex("8000000000000000"); print -x }"#,
            ))
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{backend_arg}");
        assert_eq!(String::from_utf8_lossy(&out.stdout), "", "{backend_arg}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("integer overflow"),
            "{backend_arg}: {stderr}"
        );
    }
}

#[test]
fn float_array_keys() {
    // Floating-point keys are converted to strings, and can be mixed with integer keys.
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(String::from(*backend_arg))
            .arg(String::from(
                r#"BEGIN {
                    x = 2.0; b[x] = "two"; print b[2], length(b)
                    for (i = 1; i <= 4; i++) a[i / 2] = i
                    n = 0; for (k in a) n++
                    print n, a[0.5], a["1.5"], a[2]
                    for (i = 1; i <= 3; i++) c[i * 2] = i
                    print c[2], c[4], c["6"]
                }"#,
            ))
            .assert()
            .success()
            .stdout(String::from("two 1\n4 1 3 4\n1 2 3\n"));
    }
}

#[test]
fn argv0_is_program_name() {
    // As in gawk, ARGV[0] is the name zawk was invoked with, without its directory.
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(String::from(*backend_arg))
            .arg(String::from(r#"BEGIN { print ARGV[0], ARGC, ARGV[1] }"#))
            .arg(String::from("x"))
            .assert()
            .success()
            .stdout(String::from("zawk 2 x\n"));
    }
}

#[test]
fn large_integer_literals() {
    // Integer literals that are not exact as doubles (beyond 2^53, including those outside the
    // i64 range) are parsed as floats, as in gawk.
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(String::from(*backend_arg))
            .arg(String::from(
                r#"BEGIN {
                    print (100000000000000000000 == 1e20), (9223372036854775808 == 2^63)
                    print (-9223372036854775808 == -2^63), (0xffffffffffffffff == 2^64 - 1)
                    print 9223372036854775807, 0x7fffffffffffffff, 0x1F
                }"#,
            ))
            .assert()
            .success()
            .stdout(String::from(
                "1 1\n1 1\n9223372036854775808 9223372036854775808 31\n",
            ));
    }
}

#[test]
fn many_closed_output_files() {
    // Writing to many files, closing each one, must not keep a writer thread per file: this used
    // to fail to spawn a thread after ~16k files.
    const N: usize = 20000;
    let input: String = (1..=N).map(|i| format!("{}\n", i)).collect();
    let tmp = tempdir().unwrap();
    let dir = tmp.path().to_str().unwrap();
    Command::cargo_bin("zawk")
        .unwrap()
        .args(["-v", &format!("d={}", dir)])
        .arg(r#"{ f = d "/o" $1; print > f; close(f) } END { print NR }"#)
        .write_stdin(input)
        .assert()
        .success()
        .stdout(format!("{}\n", N));
    assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), N);
    assert_eq!(
        read_to_string(tmp.path().join(format!("o{}", N))).unwrap(),
        format!("{}\n", N)
    );
}

#[test]
fn many_unclosed_output_files() {
    // `print > ($1 ".txt")` without `close`: the number of writer threads is capped by closing
    // the least recently used files (reopened for appending), instead of aborting after ~16k
    // threads.
    const N: usize = 20000;
    let input: String = (0..2 * N).map(|i| format!("{}\n", i)).collect();
    let tmp = tempdir().unwrap();
    let dir = tmp.path().to_str().unwrap();
    Command::cargo_bin("zawk")
        .unwrap()
        .args(["-v", &format!("d={}", dir), "-v", &format!("n={}", N)])
        .arg(r#"{ print > (d "/o" ($1 % n)) } END { print NR }"#)
        .write_stdin(input)
        .assert()
        .success()
        .stdout(format!("{}\n", 2 * N));
    assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), N);
    for i in [0, 1, N / 2, N - 1] {
        let data = read_to_string(tmp.path().join(format!("o{}", i))).unwrap();
        assert_eq!(data, format!("{}\n{}\n", i, i + N), "file o{}", i);
    }
}

#[test]
fn next_in_end_is_error() {
    // `next`/`nextfile` in END used to jump back to the main loop and rerun END forever.
    for prog in [r#"END { print "a"; next }"#, "END { nextfile }"] {
        for backend_arg in BACKEND_ARGS {
            let out = Command::cargo_bin("zawk")
                .unwrap()
                .arg(backend_arg)
                .arg(prog)
                .write_stdin("x\n")
                .timeout(std::time::Duration::from_secs(10))
                .assert()
                .failure()
                .stdout("")
                .get_output()
                .clone();
            assert!(String::from_utf8_lossy(&out.stderr).contains("used in END action"));
        }
    }
}

#[test]
fn close_output_command() {
    for backend_arg in BACKEND_ARGS {
        // close() waits for the command, so its output comes before later output, and earlier
        // output comes before the command's.
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(String::from(*backend_arg))
            .arg(String::from(
                r#"BEGIN { print "header"; print "b\na" | "sleep 0.2; sort"; close("sleep 0.2; sort"); print "done" }"#,
            ))
            .assert()
            .success()
            .stdout(String::from("header\na\nb\ndone\n"));
        // Commands still open at exit are waited for.
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(String::from(*backend_arg))
            .arg(String::from(
                r#"BEGIN { print "b\na" | "sleep 0.2; sort" }"#,
            ))
            .assert()
            .success()
            .stdout(String::from("a\nb\n"));
        // close() returns the exit status of an output or input command, 0 for files, and -1
        // for names that were never opened or are already closed.
        let tmp = tempdir().unwrap();
        let out = tmp.path().join("out.txt");
        let prog = format!(
            r#"BEGIN {{
                print "x" | "cat >/dev/null; exit 3"; print close("cat >/dev/null; exit 3")
                print close("never opened")
                print "y" > "{0}"; print close("{0}"); print close("{0}")
                "echo hi" | getline v; print close("echo hi"); print close("echo hi")
                "echo hi; exit 4" | getline v; print close("echo hi; exit 4")
                print close("cat >/dev/null; exit 3")
            }}"#,
            out.to_str().unwrap()
        );
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(String::from(*backend_arg))
            .arg(prog)
            .assert()
            .success()
            .stdout(String::from("3\n-1\n0\n-1\n0\n-1\n4\n-1\n"));
        // A command killed by a signal gives 256 plus the signal number, as in gawk.
        #[cfg(unix)]
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(String::from(*backend_arg))
            .arg(String::from(
                r#"BEGIN { print system("kill -9 $$"); "kill -9 $$" | getline; print close("kill -9 $$") }"#,
            ))
            .assert()
            .success()
            .stdout(String::from("265\n265\n"));
    }
}

#[test]
fn system_flushes_output() {
    for backend_arg in BACKEND_ARGS {
        // Pending stdout output appears before the command's output.
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(String::from(*backend_arg))
            .arg(String::from(
                r#"BEGIN { printf "a"; system("echo b"); print "c" }"#,
            ))
            .assert()
            .success()
            .stdout(String::from("ab\nc\n"));
        // Output files are flushed, so the command sees their contents.
        let tmp = tempdir().unwrap();
        let out = tmp.path().join("out.txt");
        let prog = format!(
            r#"BEGIN {{ print "x" > "{0}"; system("cat {0}"); print "y" }}"#,
            out.to_str().unwrap()
        );
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(String::from(*backend_arg))
            .arg(prog)
            .assert()
            .success()
            .stdout(String::from("x\ny\n"));
    }
}

#[test]
fn system2_flushes_output() {
    for backend_arg in BACKEND_ARGS {
        // As with `system()`, output files are flushed, so the command sees their contents.
        let tmp = tempdir().unwrap();
        let out = tmp.path().join("out.txt");
        let prog = format!(
            r#"BEGIN {{ print "x" > "{0}"; printf "y" > "{0}"; m = system2("cat {0}"); print m["stdout"] }}"#,
            out.to_str().unwrap()
        );
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(String::from(*backend_arg))
            .arg(prog)
            .assert()
            .success()
            .stdout(String::from("x\ny\n"));
    }
}

#[test]
fn environ_passed_to_commands() {
    // As in gawk, changes to ENVIRON are passed to system, getline and print pipes.
    let prog = r#"BEGIN {
        ENVIRON["ZAWK_T1"] = "bar"; delete ENVIRON["ZAWK_T2"]
        system("echo s=$ZAWK_T1 t=$ZAWK_T2")
        "echo g=$ZAWK_T1" | getline v; print v
        print "p" | "cat; echo $ZAWK_T1"
    }"#;
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .env("ZAWK_T2", "gone")
            .arg(String::from(*backend_arg))
            .arg(String::from(prog))
            .assert()
            .success()
            .stdout(String::from("s=bar t=\ng=bar\np\nbar\n"));
    }
}

#[test]
fn match_with_array() {
    // gawk's match(s, re, arr): arr[0] is the whole match, arr[n] the n-th capture group, and
    // arr[n, "start"] / arr[n, "length"] their positions; a failed match clears arr.
    let prog = r#"BEGIN {
        n = match("foo=bar42 baz", /([a-z]+)=([a-z]+)([0-9]+)?/, m)
        print n, RSTART, RLENGTH, m[0], m[1], m[2], m[3]
        match("xx abc123", /([a-z]+)([0-9]+)/, a)
        print a[0], a[1], a[2], a[1, "start"], a[1, "length"], a[2, "start"]
        print match("zzz", /q(.)/, a), RSTART, RLENGTH, length(a)
    }"#;
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(String::from(*backend_arg))
            .arg(String::from(prog))
            .assert()
            .success()
            .stdout(String::from(
                "1 1 9 foo=bar42 foo bar 42\nabc123 abc 123 4 3 7\n0 0 -1 0\n",
            ));
    }
}

#[test]
fn match_with_array_subsep() {
    // The "start"/"length" keys are joined with the current SUBSEP, and are written even when the
    // array is only ever indexed by numbers.
    let cases: &[(&str, &str)] = &[
        (
            r#"BEGIN { SUBSEP = ":"; match("foo123", /[0-9]+/, m); print m[0, "start"], m["0:length"] }"#,
            "4 3\n",
        ),
        (
            r#"BEGIN { print match("ab", /(a)(b)/, m), length(m), m[1], m[2] }"#,
            "1 9 a b\n",
        ),
        (
            r#"BEGIN { match("xab", /(a)(b)/, m); for (i = 0; i < 3; i++) printf "%s ", m[i]; print "" }"#,
            "ab a b \n",
        ),
    ];
    for (prog, out) in cases {
        for backend_arg in BACKEND_ARGS {
            Command::cargo_bin("zawk")
                .unwrap()
                .arg(String::from(*backend_arg))
                .arg(String::from(*prog))
                .assert()
                .success()
                .stdout(String::from(*out));
        }
    }
}

#[test]
fn match_with_named_groups() {
    // A named group `(?P<n>...)` is stored under its number and under its name, with its position.
    let cases: &[(&str, &str)] = &[
        (
            r#"BEGIN { match("ab12", /(?P<n>\d+)/, m); print m[1], m["n"], m["n", "start"], m["n", "length"], length(m) }"#,
            "12 12 3 2 9\n",
        ),
        // a dynamic regex, and one needing the leftmost-longest match
        (
            r#"BEGIN { re = "(?P<k>[a-z]+)=(?P<v>[0-9]*)"; match("x a=17", re, m); print m["k"], m["v"] }"#,
            "a 17\n",
        ),
        (
            r#"BEGIN { match("abcd", /(?P<w>a|ab|abc)(?P<r>d?)/, m); print m["w"], m["r"] }"#,
            "abc d\n",
        ),
        // a group that did not participate is absent, as for numbered groups
        (
            r#"BEGIN { match("ab", /a(?P<x>z)?b/, m); print ("x" in m), (2 in m), length(m) }"#,
            "0 0 3\n",
        ),
        (
            r#"BEGIN { print match("1.2.3.4 - \"GET /a\"", /(?P<ip>\S+) .* "(?P<method>\w+) (?P<path>\S+)"/, m), m["ip"], m["method"], m["path"] }"#,
            "1 1.2.3.4 GET /a\n",
        ),
        (
            r#"BEGIN { print match "k=v" { /(?P<key>\w+)=(?P<val>\w+)/ as m => m["key"] "|" m["val"], _ => "none" } }"#,
            "k|v\n",
        ),
    ];
    for (prog, out) in cases {
        for backend_arg in BACKEND_ARGS {
            Command::cargo_bin("zawk")
                .unwrap()
                .arg(String::from(*backend_arg))
                .arg(String::from(*prog))
                .assert()
                .success()
                .stdout(String::from(*out));
        }
    }
}

#[test]
fn redirect_open_failure_is_fatal() {
    // As in gawk, an output file that cannot be opened stops the program with an error, after
    // the output printed so far.
    let tmp = tempdir().unwrap();
    let bad = tmp.path().join("missing-dir").join("out.txt");
    let bad = bad.to_str().unwrap();
    let progs = [
        format!(
            r#"BEGIN {{ print "before"; print "x" > "{}"; print "after" }}"#,
            bad
        ),
        format!(
            r#"BEGIN {{ print "before"; printf "%s\n", "x" >> "{}"; print "after" }}"#,
            bad
        ),
    ];
    for backend_arg in BACKEND_ARGS {
        for prog in &progs {
            let output = Command::cargo_bin("zawk")
                .unwrap()
                .arg(String::from(*backend_arg))
                .arg(prog)
                .output()
                .unwrap();
            assert_eq!(output.status.code(), Some(2), "{} {}", backend_arg, prog);
            assert_eq!(
                String::from_utf8_lossy(&output.stdout),
                "before\n",
                "{}",
                backend_arg
            );
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                stderr.contains("cannot redirect to"),
                "{}: {}",
                backend_arg,
                stderr
            );
        }
        // Reopening a file after close() truncates it again for `>`, and appends for `>>`.
        let out = tmp.path().join("ok.txt");
        let prog = format!(
            r#"BEGIN {{ f = "{0}"; print "1" > f; print "2" > f; close(f); print "3" >> f; close(f);
                       print "4" > f; close(f); while ((getline l < f) > 0) print l }}"#,
            out.to_str().unwrap()
        );
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(String::from(*backend_arg))
            .arg(prog)
            .assert()
            .success()
            .stdout(String::from("4\n"));
    }
}

#[test]
fn dev_stdout_stderr_keep_program_order() {
    // print > "/dev/stdout" shares the buffer of standard output, and print > "/dev/stderr" is
    // written after flushing standard output, so the merged output is in program order.
    let zawk = assert_cmd::cargo::cargo_bin("zawk");
    let prog = r#"BEGIN { print "1"; print "2" > "/dev/stderr"; print "3" > "/dev/stdout";
                         printf "4\n" > "/dev/stderr"; print "5" }
                  { print "o" $0; print "e" $0 > "/dev/stderr" }"#;
    for backend_arg in BACKEND_ARGS {
        let output = std::process::Command::new("sh")
            .arg("-c")
            .arg(r#""$0" "$1" "$2" 2>&1"#)
            .arg(&zawk)
            .arg(backend_arg)
            .arg(prog)
            .stdin(File::open(test_data_file("a.txt")).unwrap())
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", backend_arg);
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "1\n2\n3\n4\n5\noline one\neline one\noline two\neline two\n",
            "{}",
            backend_arg
        );
    }
}

fn test_data_file(name: &str) -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/compat/data")
        .join(name)
}

#[test]
fn exit_codes_follow_gawk() {
    // As in gawk: 1 for usage and syntax errors, 2 for other fatal errors.
    let cases: &[(&[&str], i32)] = &[
        (&["BEGIN { print 1 +"], 1),
        // Static errors gawk reports while parsing are syntax errors too.
        (&["function f(a, a) { } BEGIN { }"], 1),
        (&["function f(NR) { } BEGIN { }"], 1),
        (&["function f() { } function f() { } BEGIN { }"], 1),
        (&["function length() { } BEGIN { }"], 1),
        (&["BEGIN { return 1 }"], 1),
        (&["BEGIN { next }"], 1),
        (&["BEGIN { nextfile }"], 1),
        (&["END { next }"], 1),
        (&["BEGIN { break }"], 1),
        (&["--bogus-option", "BEGIN { }"], 1),
        (&["-v", "x", "BEGIN { }"], 1),
        (&[], 1),
        (&["BEGIN { x = 0; print 1 % x }"], 2),
        (&["BEGIN { f() }"], 2),
        (&["BEGIN { a = 1; a[1] = 2 }"], 2),
        (&["-v", "1x=2", "BEGIN { }"], 2),
        (&["-f", "/nonexistent/prog.awk"], 2),
        (&["{ print }", "/nonexistent/input.txt"], 2),
        (&["BEGIN { exit 3 }"], 3),
        (&["--version"], 0),
    ];
    for backend_arg in BACKEND_ARGS {
        for (args, code) in cases {
            let output = Command::cargo_bin("zawk")
                .unwrap()
                .arg(String::from(*backend_arg))
                .args(*args)
                .output()
                .unwrap();
            assert_eq!(
                output.status.code(),
                Some(*code),
                "{} {:?}",
                backend_arg,
                args
            );
        }
    }
}

#[test]
fn div_by_zero_is_fatal() {
    // As in gawk, `/` by zero halts with an error (exit code 2) instead of producing inf/nan.
    let progs = [
        r#"BEGIN { x = 0; print 1 / x }"#,
        r#"BEGIN { print 0 / 0 }"#,
        r#"BEGIN { y = 5; y /= 0; print y }"#,
        r#"BEGIN { x = "abc"; print 1 / x }"#,
    ];
    for backend_arg in BACKEND_ARGS {
        for prog in progs {
            let output = Command::cargo_bin("zawk")
                .unwrap()
                .arg(String::from(*backend_arg))
                .arg(String::from(prog))
                .output()
                .unwrap();
            assert_eq!(output.status.code(), Some(2), "{} {}", backend_arg, prog);
            assert!(output.stdout.is_empty());
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                stderr.contains("division by zero attempted"),
                "{} {}: {}",
                backend_arg,
                prog,
                stderr
            );
        }
    }
}

#[test]
fn parquet_input() {
    // -i parquet: $1..$NF are the columns, FI maps column names, $0 is the row as JSON, nested
    // values (LIST, STRUCT, MAP) and JSON columns are JSON text.
    let demo = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/types.parquet");
    let cases = [
        (
            r#"{ print $1, $2, $FI["age"], $FI["amount"], $FI["active"], NF }"#,
            "1 Alice 30 12345.67 1 14\n2 Bob 张三 25 -0.50 0 14\n3  41   14\n",
        ),
        (
            r#"NR == 1 { print $FI["tags"]; print $FI["addr"]; print $FI["attrs"]; print $FI["doc"]; print $FI["uid"], $FI["ts"] }"#,
            "[1,2,3]\n{\"city\":\"Beijing\",\"zip\":100000}\n{\"k1\":\"v1\"}\n{\"a\": [true, null]}\na0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11 2024-01-15 10:30:00\n",
        ),
        (
            r#"NR == 2"#,
            "{\"id\":2,\"name\":\"Bob 张三\",\"age\":25,\"score\":null,\"active\":false,\"born\":\"1970-01-01\",\"ts\":\"1999-12-31 23:59:59.123\",\"amount\":-0.50,\"tags\":[],\"addr\":{\"city\":null,\"zip\":0},\"attrs\":{},\"doc\":null,\"uid\":null,\"note\":null}\n",
        ),
        (
            r#"{ s += $FI["age"] } END { print NR, s, $FI["missing"] "|" }"#,
            "3 96 |\n",
        ),
    ];
    for backend_arg in BACKEND_ARGS {
        for (prog, expected) in cases {
            Command::cargo_bin("zawk")
                .unwrap()
                .arg(String::from(*backend_arg))
                .args(["-i", "parquet", prog])
                .arg(&demo)
                .assert()
                .success()
                .stdout(String::from(expected));
        }
        // Standard input, and an error for a file that is not Parquet.
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(String::from(*backend_arg))
            .args(["-i", "parquet", r#"{ print $FI["name"] }"#])
            .pipe_stdin(&demo)
            .unwrap()
            .assert()
            .success()
            .stdout("Alice\nBob 张三\n\n");
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(String::from(*backend_arg))
            .args(["-i", "parquet", "{ print }", "Cargo.toml"])
            .assert()
            .code(2);
    }
}

#[test]
fn parquet_projection() {
    // Only the columns that the program reads are decoded; the others are null, which no program
    // can tell apart: `$0` (and a field set the analysis cannot tell) reads every column.
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let types = dir.join("types.parquet");
    let demo = dir.join("demo.parquet");
    let cases = [
        (
            r#"{ print $2, $FI["age"] }"#,
            "Alice 30\nBob 张三 25\n 41\n",
        ),
        (r#"END { print NR }"#, "3\n"),
        (r#"{ i = 2; print $i, NF }"#, "Alice 14\nBob 张三 14\n 14\n"),
        (
            r#"function f(i) { return $i } { print f(3) }"#,
            "30\n25\n41\n",
        ),
        (
            r#"function g(a) { return $FI[a["c"]] } { m["c"] = "name"; print g(m) }"#,
            "Alice\nBob 张三\n\n",
        ),
        (r#"{ print $FI["missing"] "|" $1 }"#, "|1\n|2\n|3\n"),
        (
            r#"{ n = $FI["id"] } END { print n; print $0 }"#,
            "3\n{\"id\":3,\"name\":null,\"age\":41,\"score\":-1e300,\"active\":null,\"born\":null,\"ts\":null,\"amount\":null,\"tags\":null,\"addr\":null,\"attrs\":null,\"doc\":null,\"uid\":null,\"note\":\"\"}\n",
        ),
    ];
    for backend_arg in BACKEND_ARGS {
        for (prog, expected) in cases {
            Command::cargo_bin("zawk")
                .unwrap()
                .arg(String::from(*backend_arg))
                .args(["-i", "parquet", prog])
                .arg(&types)
                .assert()
                .success()
                .stdout(String::from(expected));
        }
        // With several files, positions are the columns of the first one, names are looked up in
        // each file.
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(String::from(*backend_arg))
            .args(["-i", "parquet", r#"{ print $2, $FI["age"] }"#])
            .arg(&demo)
            .arg(&types)
            .assert()
            .success()
            .stdout("Jackie 48\nLove 49\nLeo 24\nLucas 10\nLaura 8\nAlice 30\nBob 张三 25\n 41\n");
    }
}

#[test]
fn json_input() {
    // -i json: the elements of an array (or the records a JSONPath after `#` selects) are read as
    // JSON Lines; an object is one record, a string or number is a record of plain text.
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let array = dir.join("demo-array.json").to_str().unwrap().to_string();
    let doc = dir.join("demo.json").to_str().unwrap().to_string();
    let data = format!("{}#$.data", doc);
    let cases: [(&[&str], &str, String); 8] = [
        (
            &["-i", "json"],
            r#"{ print NR, $FI["name"], $3, NF }"#,
            array.clone(),
        ),
        (
            &["-i", "json"],
            r#"{ print NR, $FI["name"], $3, NF }"#,
            data.clone(),
        ),
        // `.json` files are read as JSON without `-i`.
        (&[], r#"{ print NR, $FI["name"], $3, NF }"#, data.clone()),
        (&[], "NR == 2", array.clone()),
        (
            &[],
            r#"{ print $FI["msg"], $FI["success"]; print $FI["data"] }"#,
            doc.clone(),
        ),
        (
            &[],
            r#"{ print $0 "|" $1 "|" NF }"#,
            format!("{}#$.msg", doc),
        ),
        (
            &[],
            r#"{ print $FI["name"] }"#,
            format!("{}#$.data[?@.age > 18]", doc),
        ),
        (
            &[],
            r#"{ print FILENAME == ARGV[1] }"#,
            format!("{}#$.data[0]", doc),
        ),
    ];
    let expected = [
        "1 Jackie 18 3\n2 John 20 3\n",
        "1 Jackie 18 3\n2 John 20 3\n",
        "1 Jackie 18 3\n2 John 20 3\n",
        "{\"id\":2,\"name\":\"John\",\"age\":20}\n",
        "family members 1\n[{\"id\":1,\"name\":\"Jackie\",\"age\":18},{\"id\":2,\"name\":\"John\",\"age\":20}]\n",
        "family members|family members|1\n",
        "John\n",
        "0\n",
    ];
    for backend_arg in BACKEND_ARGS {
        for ((args, prog, file), expected) in cases.iter().zip(expected) {
            Command::cargo_bin("zawk")
                .unwrap()
                .arg(String::from(*backend_arg))
                .args(*args)
                .arg(prog)
                .arg(file)
                .assert()
                .success()
                .stdout(expected);
        }
        // Standard input, and an error for a file that is not JSON.
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(String::from(*backend_arg))
            .args(["-i", "json", r#"{ print $FI["name"] }"#])
            .pipe_stdin(&array)
            .unwrap()
            .assert()
            .success()
            .stdout("Jackie\nJohn\n");
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(String::from(*backend_arg))
            .args(["-i", "json", "{ print }", "Cargo.toml"])
            .assert()
            .code(2);
    }
}

#[test]
fn json_lines_and_text_in_json_files() {
    // A `.json` file of JSON Lines is read as JSON Lines, and one that does not start with `{` or
    // `[` is read as text without `-i`.
    let tmp = tempdir().unwrap();
    let lines = tmp.path().join("lines.json");
    File::create(&lines)
        .unwrap()
        .write_all(b"{\"a\":1}\n{\"a\":2.50}\n")
        .unwrap();
    let text = tmp.path().join("text.json");
    File::create(&text).unwrap().write_all(b"a b c\n").unwrap();
    for backend_arg in BACKEND_ARGS {
        for args in [&[][..], &["-i", "json"][..]] {
            Command::cargo_bin("zawk")
                .unwrap()
                .arg(String::from(*backend_arg))
                .args(args)
                .arg(r#"{ print NR, $FI["a"] }"#)
                .arg(&lines)
                .assert()
                .success()
                .stdout("1 1\n2 2.50\n");
        }
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(String::from(*backend_arg))
            .arg("{ print $2 }")
            .arg(&text)
            .assert()
            .success()
            .stdout("b\n");
    }
}

#[test]
fn jsonl_and_parquet_input_by_extension() {
    // `.jsonl`/`.ndjson` files are read as `-i jsonl`, and `.parquet` files that start with the
    // `PAR1` magic as `-i parquet`, without `-i`; so `-o parquet` output reads back as is.
    let tmp = tempdir().unwrap();
    let jsonl = tmp.path().join("rows.jsonl");
    File::create(&jsonl)
        .unwrap()
        .write_all(b"{\"name\":\"a\",\"age\":1}\n{\"name\":\"b\",\"age\":2}\n")
        .unwrap();
    let ndjson = tmp.path().join("rows.NDJSON");
    std::fs::copy(&jsonl, &ndjson).unwrap();
    let parquet = tmp.path().join("rows.parquet");
    let out = Command::cargo_bin("zawk")
        .unwrap()
        .args([
            "-o",
            "parquet",
            "BEGIN { print \"name\", \"age:INT64\"; print \"a\", 1; print \"b\", 2 }",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    std::fs::write(&parquet, &out.stdout).unwrap();
    // A `.parquet` file that is not Parquet is read as text.
    let text = tmp.path().join("text.parquet");
    File::create(&text).unwrap().write_all(b"x y\n").unwrap();
    for backend_arg in BACKEND_ARGS {
        for file in [&jsonl, &ndjson, &parquet] {
            Command::cargo_bin("zawk")
                .unwrap()
                .arg(String::from(*backend_arg))
                .arg(r#"{ print NR, $FI["name"], $FI["age"] }"#)
                .arg(file)
                .assert()
                .success()
                .stdout("1 a 1\n2 b 2\n");
        }
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(String::from(*backend_arg))
            .arg(r#"{ print $FI["age"] }"#)
            .arg(&jsonl)
            .arg(&ndjson)
            .assert()
            .success()
            .stdout("1\n2\n1\n2\n");
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(String::from(*backend_arg))
            .arg("{ print $2 }")
            .arg(&text)
            .assert()
            .success()
            .stdout("y\n");
    }
}

#[test]
fn unreadable_input_is_fatal_with_regex_separators() {
    // With a regex FS, a custom RS, paragraph mode, or FS assigned in a rule, records are read by
    // the regex splitter. An input file that cannot be read stops the program with an error, as
    // with the default separators and in gawk, instead of being read as empty input.
    let tmp = tempdir().unwrap();
    let ok = tmp.path().join("ok.txt");
    File::create(&ok).unwrap().write_all(b"a,b\n").unwrap();
    let ok = ok.to_str().unwrap();
    let missing = tmp.path().join("missing.txt");
    let missing = missing.to_str().unwrap();
    let cases: &[&[&str]] = &[
        &["-F[,;]", "{ print $1 }"],
        &["-vRS=x", "{ print }"],
        &["-vRS=", "{ print }"],
        &["{ FS = \":\" } { print $1 }"],
    ];
    for backend_arg in BACKEND_ARGS {
        for args in cases {
            for files in [vec![missing, ok], vec![ok, missing]] {
                let output = Command::cargo_bin("zawk")
                    .unwrap()
                    .arg(backend_arg)
                    .args(*args)
                    .args(&files)
                    .output()
                    .unwrap();
                assert_eq!(
                    output.status.code(),
                    Some(2),
                    "{} {:?} {:?}",
                    backend_arg,
                    args,
                    files
                );
                let stderr = String::from_utf8_lossy(&output.stderr);
                assert!(
                    stderr.contains("missing.txt"),
                    "{} {:?}: {}",
                    backend_arg,
                    args,
                    stderr
                );
            }
        }
        // `getline < file` still returns -1 rather than failing; a failing command that prints
        // nothing is just at EOF (its status is reported by close()), as in gawk.
        let prog = format!(
            r#"BEGIN {{ RS = "x"; print (getline l < "{}"); print ("cat {} 2>/dev/null" | getline l) }}"#,
            missing, missing
        );
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .arg(prog)
            .assert()
            .success()
            .stdout("-1\n0\n");
    }
}

#[test]
fn default_fs_records_across_buffers() {
    // With the default FS, records longer than the read buffer (which then grows), and records
    // that cross buffer boundaries, keep all their fields: a record of a 100-byte field and a
    // 1-byte field must not become a single field, and a field before trailing whitespace must
    // not include it.
    let mut input = String::new();
    let mut seed = 7u64;
    let mut next = |n: u64| {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (seed >> 33) % n
    };
    for _ in 0..200 {
        for _ in 0..next(6) {
            input.push_str([" ", "  ", "\t", " \t ", ""][next(5) as usize]);
            let len = [1, 3, 10, 63, 64, 65, 100, 300, 1000][next(9) as usize];
            input.push_str(&"x".repeat(len));
        }
        input.push_str(["", " ", "\t"][next(3) as usize]);
        input.push('\n');
    }
    let expected: String = input
        .lines()
        .map(|line| {
            let fields: Vec<_> = line.split_ascii_whitespace().collect();
            let mut s = fields.len().to_string();
            for f in fields {
                s.push_str(&format!(" {}", f.len()));
            }
            s + "\n"
        })
        .collect();
    let prog = r#"{ s = NF; for (i = 1; i <= NF; i++) s = s " " length($i); print s }"#;
    for backend_arg in BACKEND_ARGS {
        for chunk_size in ["64", "100", "1000", "8192"] {
            let output = Command::cargo_bin("zawk")
                .unwrap()
                .arg(backend_arg)
                .arg("--chunk-size")
                .arg(chunk_size)
                .arg(prog)
                .write_stdin(input.clone())
                .output()
                .unwrap();
            assert!(output.status.success(), "{} {}", backend_arg, chunk_size);
            assert!(
                String::from_utf8_lossy(&output.stdout) == expected,
                "{} --chunk-size {}: fields differ",
                backend_arg,
                chunk_size
            );
        }
    }
}

#[test]
fn char_functions_across_ascii_and_utf8_chunks() {
    // With small buffers, all-ASCII chunks (whose strings count chars as bytes) alternate with
    // chunks that hold UTF-8 text; the results must not depend on which chunk a record is in.
    let mut input = String::new();
    for i in 0..400 {
        if i % 7 == 3 {
            input.push_str(&format!("{i} héllo wörld 中文 latency={i}ms end\n"));
        } else {
            input.push_str(&format!("{i} hello world latency={i}ms end\n"));
        }
    }
    let expected: String = input
        .lines()
        .map(|line| {
            let chars: Vec<char> = line.chars().collect();
            let pos = line.find("latency=").unwrap();
            let rstart = line[..pos].chars().count() + 1;
            let rlength = line[pos..].find("ms").unwrap() + 2;
            let sub: String = chars[2..8.min(chars.len())].iter().collect();
            format!(
                "{} {} {} {} {} {}\n",
                chars.len(),
                rstart,
                rlength,
                rstart,
                sub,
                line.split(' ').nth(1).unwrap().to_uppercase()
            )
        })
        .collect();
    let prog = r#"{ match($0, /latency=[0-9]+ms/); print length($0), RSTART, RLENGTH, index($0, "latency="), substr($0, 3, 6), toupper($2) }"#;
    for backend_arg in BACKEND_ARGS {
        for extra in [
            &["--chunk-size", "64"][..],
            &["--chunk-size", "200"],
            &["--chunk-size", "4096"],
            &["-pr", "--chunk-size", "200"],
        ] {
            let output = Command::cargo_bin("zawk")
                .unwrap()
                .arg(backend_arg)
                .args(extra)
                .arg(prog)
                .write_stdin(input.clone())
                .output()
                .unwrap();
            assert!(output.status.success(), "{} {:?}", backend_arg, extra);
            let got = String::from_utf8_lossy(&output.stdout);
            if extra[0] == "-pr" {
                let mut got: Vec<&str> = got.lines().collect();
                let mut want: Vec<&str> = expected.lines().collect();
                got.sort_unstable();
                want.sort_unstable();
                assert_eq!(got, want, "{} {:?}", backend_arg, extra);
            } else {
                assert_eq!(got, expected, "{} {:?}", backend_arg, extra);
            }
        }
    }
}

#[test]
fn chunk_size_zero_is_rejected() {
    // A zero-sized buffer never reaches EOF: reading 0 bytes looks like a full chunk.
    Command::cargo_bin("zawk")
        .unwrap()
        .args(["--chunk-size", "0", "END { print NR }"])
        .write_stdin("a\nb\n")
        .timeout(std::time::Duration::from_secs(10))
        .assert()
        .code(1)
        .stderr("zawk: value of 'chunk-size' flag must be at least 1\n");
}

#[test]
fn empty_input_files_do_not_end_input() {
    // An empty input file, or one whose last record ends exactly at the end of a read buffer,
    // ends only that file: the following files are still read.
    let tmp = tempdir().unwrap();
    let path = |name: &str| tmp.path().join(name).to_str().unwrap().to_string();
    let (empty, f1, f2, exact) = (
        path("empty.txt"),
        path("f1.txt"),
        path("f2.txt"),
        path("exact.txt"),
    );
    File::create(&empty).unwrap();
    File::create(&f1).unwrap().write_all(b"a,1\nb,2\n").unwrap();
    File::create(&f2).unwrap().write_all(b"c,3\n").unwrap();
    // 64 bytes: with --chunk-size 64, the input ends exactly at the end of the first buffer.
    File::create(&exact)
        .unwrap()
        .write_all(format!("{}\n", "x".repeat(63)).as_bytes())
        .unwrap();
    let prog = "{ print $1 } END { print NR }";
    let cases: &[(&[&str], Vec<&String>, &str)] = &[
        (&[], vec![&empty, &f1, &empty, &f2], "a,1\nb,2\nc,3\n3\n"),
        (&["-F,"], vec![&empty, &f1, &empty, &f2], "a\nb\nc\n3\n"),
        (&["-icsv"], vec![&empty, &f1, &empty, &f2], "a\nb\nc\n3\n"),
        (&["-F,"], vec![&empty, &empty], "0\n"),
        (
            &["--chunk-size", "64"],
            vec![&exact, &f2],
            &format!("{}\nc,3\n2\n", "x".repeat(63)),
        ),
        (
            &["--chunk-size", "64", "-F,"],
            vec![&exact, &f2],
            &format!("{}\nc\n2\n", "x".repeat(63)),
        ),
    ];
    for backend_arg in BACKEND_ARGS {
        for (opts, files, expected) in cases {
            Command::cargo_bin("zawk")
                .unwrap()
                .arg(backend_arg)
                .args(*opts)
                .arg(prog)
                .args(files)
                .assert()
                .success()
                .stdout(expected.to_string());
        }
    }
}

#[test]
fn awk_builtins_cannot_be_redefined() {
    // POSIX and gawk builtins cannot be redefined, as in gawk; zawk's stdlib extensions can (see
    // tests/compat/cases/08-function-shadows-stdlib.awk).
    for name in ["length", "substr", "split", "gsub", "sprintf", "gensub"] {
        let prog = format!("function {}(s) {{ return 1 }} BEGIN {{ print 1 }}", name);
        let output = Command::cargo_bin("zawk")
            .unwrap()
            .arg(prog)
            .output()
            .unwrap();
        assert!(!output.status.success(), "{}", name);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains(&format!(
                "`{}' is a built-in function, it cannot be redefined",
                name
            )),
            "{}: {}",
            name,
            stderr
        );
    }
}

#[test]
fn special_variables_cannot_be_parameters() {
    // As in gawk, a special variable used as a parameter is an error (zawk used to ignore the
    // argument and resolve the name to the global, so assignments clobbered it).
    for (prog, name) in [
        ("function f(NR) { return NR } BEGIN { print f(3) }", "NR"),
        (
            "function f(x, NR) { NR = 5; return x } { f(1, 2); print NR }",
            "NR",
        ),
        (
            "function f(NF, FS) { return NF \"-\" FS } BEGIN { print f(3, \":\") }",
            "NF",
        ),
    ] {
        let output = Command::cargo_bin("zawk")
            .unwrap()
            .arg(prog)
            .output()
            .unwrap();
        assert!(!output.status.success(), "{}", prog);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains(&format!(
                "parameter `{}': cannot use a special variable as a function parameter",
                name
            )),
            "{}: {}",
            prog,
            stderr
        );
    }
}

#[test]
fn special_variables_cannot_be_function_names() {
    // As in gawk, a function cannot share its name with a special variable, including the ones
    // zawk adds (zawk used to accept these, leaving `NR` and `NR()` as two unrelated names).
    for name in [
        "NR",
        "FS",
        "ENVIRON",
        "PID",
        "FI",
        "MSG_SUBJECT",
        "MSG_HEADERS",
        "MSG_BODY",
    ] {
        let prog = format!("function {}() {{ return 1 }} BEGIN {{ print 1 }}", name);
        let output = Command::cargo_bin("zawk")
            .unwrap()
            .arg(prog)
            .output()
            .unwrap();
        assert!(!output.status.success(), "{}", name);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains(&format!("function name `{}' previously defined", name)),
            "{}: {}",
            name,
            stderr
        );
    }
}

#[test]
fn csv_output_of_conditional_print_argument() {
    // With -o csv, a print argument that is a conditional expression is escaped like the others
    // (it was printed as an empty field).
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .arg("-ocsv")
            .arg(r#"{ print (NR > 0 ? "x,y" : "z"), $1 }"#)
            .write_stdin("a,b\n")
            .assert()
            .success()
            .stdout("\"x,y\",\"a,b\"\n");
    }
}

#[test]
fn csv_rfc4180_backslash_and_line_breaks() {
    // Backslashes are plain data in CSV (only "" is an escape), a lone \r is kept, and -o csv
    // keeps line breaks inside quotes.
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .arg("-icsv")
            .arg(r#"{ print "[" $1 "]" "[" $2 "]" }"#)
            .write_stdin("\"C:\\new\\table\",x\na\rb,\"say \"\"hi\"\"\"\r\n")
            .assert()
            .success()
            .stdout("[C:\\new\\table][x]\n[a\rb][say \"hi\"]\n");
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .arg("-ocsv")
            .arg(r#"BEGIN { print "multi\nline", "C:\\new", "q\"q", "t\tt" }"#)
            .assert()
            .success()
            .stdout("\"multi\nline\",C:\\new,\"q\"\"q\",t\tt\n");
    }
}

#[test]
fn malformed_input_warnings() {
    // Bad JSONL lines are skipped with a warning on stderr (blank JSONL lines silently), and a CSV
    // quote that is never closed is still read, but reported. A kind of warning is reported at
    // most 5 times.
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .arg("-ijsonl")
            .arg("{ print NR, NF }")
            .write_stdin("{\"a\":1}\nbad\n\n{\"a\":2\n{}\n[1,2]\n\"x\"\n")
            .assert()
            .success()
            .stdout("1 1\n2 1\n3 2\n4 1\n")
            .stderr("zawk: warning: -:2: invalid JSON\nzawk: warning: -:4: invalid JSON\n");
        let out = Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .arg("-ijsonl")
            .arg("END { print NR }")
            .write_stdin("bad\n".repeat(8))
            .assert()
            .success()
            .stdout("0\n")
            .get_output()
            .clone();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(stderr.lines().count(), 6, "{}", stderr);
        assert!(stderr.ends_with(
            "-:5: invalid JSON\nzawk: warning: further `invalid JSON' warnings suppressed\n"
        ));
        // With and without the quoted field used by the program.
        for prog in [r#"{ print NR, "[" $2 "]" }"#, "{ print NR }"] {
            Command::cargo_bin("zawk")
                .unwrap()
                .arg(backend_arg)
                .arg("-icsv")
                .arg(prog)
                .write_stdin("x,\"y\"\"z\"\na,\"b\nc\n")
                .assert()
                .success()
                .stderr("zawk: warning: -: record 2: unterminated quoted field runs to the end of the file\n");
        }
    }
}

#[test]
fn jsonl_keys_first_seen_later() {
    // A key missing from the first record gets the next column when it shows up, and FI maps it,
    // also when `$FI[k]` is narrowed down to a constant key by `-v`.
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .arg("-ijsonl")
            .args(["-v", "k=b", "-v", "k2=c"])
            .arg(r#"{ print NR, NF, "[" $FI[k] "]" } END { print FI[k], FI[k2] }"#)
            .write_stdin("{\"a\":1}\n{\"a\":2,\"b\":9}\n{\"c\":3}\n{\"b\":8}\n")
            .assert()
            .success()
            .stdout("1 1 []\n2 2 [9]\n3 3 []\n4 3 [8]\n2 3\n");
        // A scalar first record no longer leaves later objects without columns.
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .arg("-ijson")
            .arg("{ print NR, NF, $1 }")
            .write_stdin(r#"[1, {"x":{"y":1}}]"#)
            .assert()
            .success()
            .stdout("1 1 1\n2 1 {\"y\":1}\n");
    }
}

#[test]
fn jsonl_invalid_line_adds_no_columns() {
    // A new key in a line that then fails to parse must not reach the schema: later records keep
    // their NF, and the key gets its column only when it shows up in a valid record.
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .arg("-ijsonl")
            // `FI[k]` rather than `FI["zz"]`: a constant FI key would be added to the schema up
            // front, giving `zz` a column from the first record on.
            .arg(r#"{ print NR, NF, $1, "[" $2 "]" } END { k = "zz"; print FI["a"], FI[k] }"#)
            .write_stdin("{\"a\":1}\n{\"zz\":1,bad\n{\"a\":2}\n{\"a\":3,\"zz\":5}\n")
            .assert()
            .success()
            .stdout("1 1 1 []\n2 1 2 []\n3 2 3 [5]\n1 2\n")
            .stderr("zawk: warning: -:2: invalid JSON\n");
    }
}

#[test]
fn markdown_output() {
    // -o markdown renders print records as a Markdown table: the first record is the header,
    // followed by the delimiter row; `|` in fields is escaped and tabs/newlines are kept on one line
    // (as `&#9;` and `<br>`, which `-i markdown` reads back).
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .arg("-omarkdown")
            .arg(r#"BEGIN { print "name", "age" } { print $1, $2 } END { print "a|b\tc", "x\ny" }"#)
            .write_stdin("Alice 30\nBob 25\n")
            .assert()
            .success()
            .stdout(
                "| name | age |\n| --- | --- |\n| Alice | 30 |\n| Bob | 25 |\n| a\\|b&#9;c | x<br>y |\n",
            );
    }
}

#[test]
fn markdown_output_pads_columns() {
    // Like -o table, every row of -o markdown has as many cells as the longest record: short
    // rows get empty cells and extra columns a `columnN` header.
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .args(["-itsv", "-omarkdown", "{print}"])
            .write_stdin("a\tb\nonly\nx\ty\tz\n")
            .assert()
            .success()
            .stdout("| a | b | column3 |\n| --- | --- | --- |\n| only |  |  |\n| x | y | z |\n");
    }
}

#[test]
fn table_output() {
    // -o table renders print records as a bordered table: the first record is the header,
    // numeric columns are right-aligned and short records are padded.
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .arg("-otable")
            .arg(r#"BEGIN { print "name", "age" } { print $1, $2 } END { print "张三" }"#)
            .write_stdin("Alice 30\nBob 5\n")
            .assert()
            .success()
            .stdout(
                "┌───────┬─────┐\n│ name  │ age │\n├───────┼─────┤\n│ Alice │  30 │\n│ Bob   │   5 │\n│ 张三  │     │\n└───────┴─────┘\n",
            );
    }
}

#[test]
fn jsonl_output() {
    // -o jsonl writes print records as JSON objects: the first record is the header, where
    // `name:number` and `name:boolean` set the JSON type, and missing columns are null. Invalid
    // numbers are null too, with a warning on stderr.
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .arg("-ojsonl")
            .arg(r#"BEGIN { print "name", "age:number", "ok:boolean" } { print $1, $2, $3 } END { print "a\tb" }"#)
            .write_stdin("Alice 30 1\nBob x 0\nCarol 5 no\n")
            .assert()
            .success()
            .stdout(concat!(
                r#"{"name":"Alice","age":30,"ok":true}"#,
                "\n",
                r#"{"name":"Bob","age":null,"ok":false}"#,
                "\n",
                r#"{"name":"Carol","age":5,"ok":false}"#,
                "\n",
                r#"{"name":"a\tb","age":null,"ok":null}"#,
                "\n",
            ))
            .stderr("zawk: jsonl column \"age\" (Number): 1 invalid value(s) written as null\n");
    }
}

#[test]
fn parquet_output() {
    // -o parquet writes the printed records as a Parquet file: the first record is the header,
    // where `name:TYPE` sets a column type; it is read back here with -i parquet.
    let tmpdir = tempdir().unwrap();
    let out = tmpdir.path().join("out.parquet");
    let out = out.to_str().unwrap();
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .arg("-oparquet")
            .arg("--out-file")
            .arg(out)
            .arg(r#"BEGIN { print "name", "age:int32", "ok:BOOLEAN", "d:Date", "ts:Timestamp", "j:JSON", "id:UUID" }
                { print $1, $2, $3, $4, $5, $6, $7 }"#)
            .write_stdin(
                "Alice 30 true 2024-01-02 2024-01-02T03:04:05Z {\"a\":1} 67e55044-10b1-426f-9247-bb680e5fe0c8\n\
                 Bob x 0 2024 1700000000 {} -\n",
            )
            .assert()
            .success();
        Command::cargo_bin("zawk")
            .unwrap()
            .arg("-iparquet")
            .arg("{ print $0 }")
            .arg(out)
            .assert()
            .success()
            .stdout(concat!(
                r#"{"name":"Alice","age":30,"ok":true,"d":"2024-01-02","ts":"2024-01-02 03:04:05","j":{"a":1},"id":"67e55044-10b1-426f-9247-bb680e5fe0c8"}"#,
                "\n",
                r#"{"name":"Bob","age":null,"ok":false,"d":null,"ts":"2023-11-14 22:13:20","j":{},"id":null}"#,
                "\n",
            ));
    }
    // A suffix that is not a column type is part of the name.
    Command::cargo_bin("zawk")
        .unwrap()
        .arg("-oparquet")
        .arg("--out-file")
        .arg(out)
        .arg(r#"BEGIN { print "a:nope"; print "x" }"#)
        .assert()
        .success();
    Command::cargo_bin("zawk")
        .unwrap()
        .arg("-iparquet")
        .arg("{ print $0 }")
        .arg(out)
        .assert()
        .success()
        .stdout("{\"a:nope\":\"x\"}\n");
}

#[test]
fn binary_timestamp_roundtrip_outside_nanosecond_range() {
    let tmpdir = tempdir().unwrap();
    let dates = [
        "1600-01-01 00:00:00",
        "1600-01-01 00:00:00.123456",
        "2500-01-01 00:00:00",
        "2500-01-01 00:00:00.123456",
        "1677-09-21 00:12:43.145224",
        "2262-04-11 23:47:16.854776",
        "1969-12-31 23:59:59.999999",
        "1970-01-01 00:00:00",
        "1970-01-01 00:00:00.000001",
    ];
    let input = format!("{}\n", dates.join("\n"));
    for format in ["parquet", "avro"] {
        let out = tmpdir.path().join(format!("timestamps.{format}"));
        let expected_dates: Vec<String> = dates
            .iter()
            .map(|date| {
                if format == "avro" {
                    format!("{}Z", date.replace(' ', "T"))
                } else {
                    date.to_string()
                }
            })
            .collect();
        let fields = format!("{}\n", expected_dates.join("\n"));
        let rows: String = expected_dates
            .iter()
            .map(|date| format!("{{\"ts\":\"{date}\"}}\n"))
            .collect();
        for write_backend in BACKEND_ARGS {
            Command::cargo_bin("zawk")
                .unwrap()
                .args([write_backend, "-p0", "-icsv", "-o", format, "--out-file"])
                .arg(&out)
                .arg(r#"BEGIN { print "ts:timestamp" } { print $1 }"#)
                .write_stdin(input.clone())
                .assert()
                .success()
                .stderr("");
            for read_backend in BACKEND_ARGS {
                for (program, expected) in [
                    ("{ print $1 }", &fields),
                    (r#"{ print $(FI["ts"]) }"#, &fields),
                    ("{ print $0 }", &rows),
                ] {
                    Command::cargo_bin("zawk")
                        .unwrap()
                        .args([read_backend, "-p0", "-i", format, program])
                        .arg(&out)
                        .assert()
                        .success()
                        .stdout(expected.clone())
                        .stderr("");
                }
            }
        }
    }
}

#[test]
fn parquet_output_json_column_unescaped() {
    // A `:JSON` column stores the printed value, not its TSV-escaped form: backslashes are not
    // doubled, and a JSON `\t` escape stays one escape. A raw tab inside a JSON string (invalid
    // JSON) is stored via its `\t` escaped form.
    let tmpdir = tempdir().unwrap();
    let out = tmpdir.path().join("out.parquet");
    let out = out.to_str().unwrap();
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .arg("-oparquet")
            .arg("--out-file")
            .arg(out)
            .arg(r#"BEGIN { FS = "|"; print "j:JSON" } { print $1 }"#)
            .write_stdin("{\"a\":\"C:\\\\dir\"}\n{\"a\":\"x\\ty\"}\n{\"a\":\"x\ty\"}\n{\"a\":\"plain\"}\n")
            .assert()
            .success();
        Command::cargo_bin("zawk")
            .unwrap()
            .arg("-iparquet")
            .arg("{ print $0 }")
            .arg(out)
            .assert()
            .success()
            .stdout(concat!(
                r#"{"j":{"a":"C:\\dir"}}"#,
                "\n",
                r#"{"j":{"a":"x\ty"}}"#,
                "\n",
                r#"{"j":{"a":"x\ty"}}"#,
                "\n",
                r#"{"j":{"a":"plain"}}"#,
                "\n",
            ));
    }
}

#[test]
fn parquet_input_multiline_json_column() {
    use parquet::data_type::{ByteArray, ByteArrayType, Int32Type};
    use parquet::file::properties::WriterProperties;
    use parquet::file::writer::SerializedFileWriter;
    use parquet::schema::parser::parse_message_type;
    use std::sync::Arc;

    let cases = [
        ("{\n\"x\":2\n}", r#"{"x":2}"#),
        (
            "\r\n{\r\n \"nested\": {\"values\": [1,\r\n{\"ok\": true}]}\r\n}\r\n",
            r#"{"nested":{"values":[1,{"ok":true}]}}"#,
        ),
        (
            "{\n \"n\": 12345678901234567890123, \"d\": 0.30000000000000001, \"p\": 1.10, \"q\": 1e400\n}",
            r#"{"n":12345678901234567890123,"d":0.30000000000000001,"p":1.10,"q":1e400}"#,
        ),
        (
            r#"{
 "s": "a \t b\nc\r\n\"张\u0041",
 "path": "C:\\dir\\"
}"#,
            r#"{"s":"a \t b\nc\r\n\"张\u0041","path":"C:\\dir\\"}"#,
        ),
        (r#"{"x": 3}"#, r#"{"x": 3}"#),
        ("{\n\"x\":\n}", "{\n\"x\":\n}"),
        (r#"{"x":4}"#, r#"{"x":4}"#),
    ];
    let tmpdir = tempdir().unwrap();
    let out = tmpdir.path().join("multiline.parquet");
    let schema =
        parse_message_type("message m { required int32 id; required binary j (JSON); }").unwrap();
    let mut writer = SerializedFileWriter::new(
        File::create(&out).unwrap(),
        Arc::new(schema),
        Arc::new(WriterProperties::builder().build()),
    )
    .unwrap();
    let mut group = writer.next_row_group().unwrap();
    let ids: Vec<i32> = (1..=cases.len() as i32).collect();
    let values: Vec<ByteArray> = cases
        .iter()
        .map(|(input, _)| ByteArray::from(*input))
        .collect();
    let mut col = group.next_column().unwrap().unwrap();
    col.typed::<Int32Type>()
        .write_batch(&ids, None, None)
        .unwrap();
    col.close().unwrap();
    let mut col = group.next_column().unwrap().unwrap();
    col.typed::<ByteArrayType>()
        .write_batch(&values, None, None)
        .unwrap();
    col.close().unwrap();
    group.close().unwrap();
    writer.close().unwrap();

    let mut rows = String::new();
    let mut fields = String::new();
    for (id, (input, expected)) in ids.iter().zip(cases) {
        let json = if serde_json::from_str::<serde::de::IgnoredAny>(input).is_ok() {
            expected.to_string()
        } else {
            serde_json::to_string(input).unwrap()
        };
        rows.push_str(&format!("{{\"id\":{id},\"j\":{json}}}\n"));
        fields.push_str(&format!("{id} {expected}\n"));
    }
    fields.push_str(&format!("{}\n", cases.len()));
    for backend_arg in BACKEND_ARGS {
        for (program, expected) in [
            ("{ print $0 }", rows.as_str()),
            ("{ print $1, $2 } END { print NR }", fields.as_str()),
            (
                r#"{ print $1, $(FI["j"]) } END { print NR }"#,
                fields.as_str(),
            ),
        ] {
            Command::cargo_bin("zawk")
                .unwrap()
                .args([backend_arg, "-p0", "-iparquet", program])
                .arg(&out)
                .assert()
                .success()
                .stdout(expected.to_string())
                .stderr("");
        }
    }
}

#[test]
fn avro_decimal_padded_exponents_roundtrip() {
    let tmpdir = tempdir().unwrap();
    let out = tmpdir.path().join("decimals.avro");
    for (header, input, expected, stderr) in [
        (
            "v:decimal(5,0)",
            concat!(
                "1e0000000\n1e-0000000\n1e+0000000\n-1E-0000000\n",
                "1e0000002\n1e+0000002\n100e-0000002\n-100E-0000002\n",
                "15e-0000001\n-15e-0000001\n1e0000004\n1e-000001000000\n",
            ),
            "1\n1\n1\n-1\n100\n100\n1\n-1\n2\n-2\n10000\n0\n",
            "",
        ),
        (
            "v:decimal(5,2)",
            concat!(
                "1e0000000\n1e-0000000\n1e+0000002\n",
                "15e-0000001\n-15e-0000001\n",
                "1.005e-0000000\n-1.005e+0000000\n1e-000001000000\n",
            ),
            "1.00\n1.00\n100.00\n1.50\n-1.50\n1.01\n-1.01\n0.00\n",
            "",
        ),
        (
            "v:decimal(5,0)",
            concat!(
                "1e0000005\n1e000001000000\n1e000000x\n1e-000000x\n",
                "1e-000001000000\n0e000001000000\n",
            ),
            "NULL\nNULL\nNULL\nNULL\n0\n0\n",
            "zawk: avro column \"v\" (Decimal(5, 0)): 4 invalid value(s) written as null\n",
        ),
    ] {
        let expected_rows: String = expected
            .lines()
            .map(|value| {
                let value = if value == "NULL" { "null" } else { value };
                format!("{{\"v\":{value}}}\n")
            })
            .collect();
        for write_backend in BACKEND_ARGS {
            for write_opt in ["-O0", "-O3"] {
                Command::cargo_bin("zawk")
                    .unwrap()
                    .args([
                        write_backend,
                        write_opt,
                        "-p0",
                        "-icsv",
                        "-oavro",
                        "--out-file",
                    ])
                    .arg(&out)
                    .arg(format!(r#"BEGIN {{ print "{header}" }} {{ print $1 }}"#))
                    .write_stdin(input)
                    .assert()
                    .success()
                    .stderr(stderr);
                for read_backend in BACKEND_ARGS {
                    for read_opt in ["-O0", "-O3"] {
                        for (program, expected) in [
                            ("{ print $1 }", expected),
                            ("{ print $0 }", expected_rows.as_str()),
                        ] {
                            Command::cargo_bin("zawk")
                                .unwrap()
                                .args([
                                    read_backend,
                                    read_opt,
                                    "-p0",
                                    "--null",
                                    "NULL",
                                    "-iavro",
                                    program,
                                ])
                                .arg(&out)
                                .assert()
                                .success()
                                .stdout(expected.to_owned())
                                .stderr("");
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn avro_output_and_input() {
    // -o avro writes the printed records as an Avro file (the first record is the header, where
    // `name:TYPE` sets a column type); `.avro` files are read back as -i avro without -i.
    let tmpdir = tempdir().unwrap();
    let out = tmpdir.path().join("out.avro");
    let out = out.to_str().unwrap();
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .arg("-oavro")
            .arg("--out-file")
            .arg(out)
            .arg(r#"BEGIN { print "name", "age:int", "ok:BOOLEAN", "d:Date", "ts:Timestamp", "price:decimal(10,2)", "id:UUID", "url:http" }
                { print $1, $2, $3, $4, $5, $6, $7, $8 }"#)
            .write_stdin(
                "Alice 30 true 2024-01-02 2024-01-02T03:04:05Z 12.5 67e55044-10b1-426f-9247-bb680e5fe0c8 a\n\
                 Bob x maybe 20240115 1700000000 -0.505 - b\n",
            )
            .assert()
            .success()
            .stderr(concat!(
                "zawk: warning: avro: column \"url:http\" is written as the Avro field \"url_http\" (Avro names are [A-Za-z_][A-Za-z0-9_]* and unique)\n",
                "zawk: avro column \"age\" (Int): 1 invalid value(s) written as null\n",
                "zawk: avro column \"ok\" (Bool): 1 invalid value(s) written as null\n",
                "zawk: avro column \"id\" (Uuid): 1 invalid value(s) written as null\n",
            ));
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .arg("{ print $0; print NF, $FI[\"price\"], $FI[\"ok\"] }")
            .arg(out)
            .assert()
            .success()
            .stdout(concat!(
                r#"{"name":"Alice","age":30,"ok":true,"d":"2024-01-02","ts":"2024-01-02T03:04:05Z","price":12.50,"id":"67e55044-10b1-426f-9247-bb680e5fe0c8","url_http":"a"}"#,
                "\n8 12.50 1\n",
                r#"{"name":"Bob","age":null,"ok":null,"d":"2024-01-15","ts":"2023-11-14T22:13:20Z","price":-0.51,"id":null,"url_http":"b"}"#,
                "\n8 -0.51 \n",
            ));
        // NULLs are the --null text; standard input needs -i avro.
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .args([
                "-i",
                "avro",
                "--null",
                "NULL",
                r#"{ print $FI["age"], isnull($FI["age"]) }"#,
            ])
            .pipe_stdin(out)
            .unwrap()
            .assert()
            .success()
            .stdout("30 0\nNULL 1\n");
    }
    // The existing demo file, and a file that is not Avro.
    let demo = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/demo.avro");
    Command::cargo_bin("zawk")
        .unwrap()
        .arg(r#"{ s += $FI["age"] } END { print NR, s }"#)
        .arg(&demo)
        .assert()
        .success()
        .stdout("5 139\n");
    Command::cargo_bin("zawk")
        .unwrap()
        .args(["-i", "avro", "{ print }", "Cargo.toml"])
        .assert()
        .code(2);
    // An invalid decimal type is a fatal error.
    Command::cargo_bin("zawk")
        .unwrap()
        .arg("-oavro")
        .arg("--out-file")
        .arg(out)
        .arg(r#"BEGIN { print "a:decimal(0,1)" }"#)
        .assert()
        .code(2);
}

#[test]
fn binary_input_read_as_text_warns() {
    let dir = env!("CARGO_MANIFEST_DIR");
    let avro = format!("{dir}/tests/demo.avro");
    let parquet = format!("{dir}/tests/demo.parquet");
    // Mixed with a text file, a Parquet/Avro file is read as text: warn about it.
    let err = Command::cargo_bin("zawk")
        .unwrap()
        .args(["END { }", &avro, "Cargo.toml"])
        .assert()
        .success()
        .get_output()
        .stderr
        .clone();
    assert!(
        String::from_utf8_lossy(&err)
            .contains("is a binary avro file but is read as text; use -i avro")
    );
    let err = Command::cargo_bin("zawk")
        .unwrap()
        .args(["-i", "csv", "END { }", &parquet])
        .assert()
        .success()
        .get_output()
        .stderr
        .clone();
    assert!(
        String::from_utf8_lossy(&err)
            .contains("is a binary parquet file but is read as csv; use -i parquet")
    );
    // Read in their own format: no warning.
    Command::cargo_bin("zawk")
        .unwrap()
        .args(["END { }", &avro])
        .assert()
        .success()
        .stderr("");
    Command::cargo_bin("zawk")
        .unwrap()
        .args(["END { }", &parquet])
        .assert()
        .success()
        .stderr("");
}

#[test]
fn header_only_output_warns() {
    // The first record printed is the header: with no data rows, a warning says so.
    for format in ["jsonl", "parquet", "avro"] {
        let out = Command::cargo_bin("zawk")
            .unwrap()
            .args(["-o", format, r#"{ print "x", "a" }"#])
            .write_stdin("1\n")
            .output()
            .unwrap();
        assert!(out.status.success());
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains(&format!("-o {}: only the header was printed, no data rows", format)),
            "{}: {}",
            format,
            err
        );
        let out = Command::cargo_bin("zawk")
            .unwrap()
            .args(["-o", format, r#"{ print "x", "a" }"#])
            .write_stdin("1\n2\n")
            .output()
            .unwrap();
        assert!(!String::from_utf8_lossy(&out.stderr).contains("no data rows"));
    }
}

#[test]
fn infer_types_empty_is_null() {
    // An empty :auto value is null in -o jsonl, as in -o parquet and -o avro; an empty :string
    // value stays an empty string.
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .args([*backend_arg, "-ojsonl", "--infer-types"])
            .arg(r#"BEGIN { print "a", "b:string" } { print $1, $2 }"#)
            .write_stdin("\t\n1\tx\n")
            .args(["-F", "\t"])
            .assert()
            .success()
            .stdout("{\"a\":null,\"b\":\"\"}\n{\"a\":1,\"b\":\"x\"}\n");
    }
}

#[test]
fn infer_types_output() {
    // `:auto` (and --infer-types for columns without a suffix) keeps numbers and booleans typed:
    // per value for -o jsonl, per column from the first rows for -o parquet.
    let input = "1 Jackie 48 true 007\n2 Love 4.5 FALSE 123\n";
    let program =
        r#"NR==1 { print "id", "name", "age", "ok", "zip" } { print $1, $2, $3, $4, $5 }"#;
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .args([backend_arg, "-ojsonl", "--infer-types", program])
            .write_stdin(input)
            .assert()
            .success()
            .stdout(concat!(
                r#"{"id":1,"name":"Jackie","age":48,"ok":true,"zip":"007"}"#,
                "\n",
                // -o jsonl infers each value on its own, so the same column can mix types.
                r#"{"id":2,"name":"Love","age":4.5,"ok":false,"zip":123}"#,
                "\n",
            ));
        Command::cargo_bin("zawk")
            .unwrap()
            .args([backend_arg, "-ojsonl"])
            .arg(r#"NR==1 { print "id:auto", "age" } { print $1, $3 }"#)
            .write_stdin(input)
            .assert()
            .success()
            .stdout("{\"id\":1,\"age\":\"48\"}\n{\"id\":2,\"age\":\"4.5\"}\n");
    }
    let tmpdir = tempdir().unwrap();
    let out = tmpdir.path().join("auto.parquet");
    let out = out.to_str().unwrap();
    Command::cargo_bin("zawk")
        .unwrap()
        .args(["-oparquet", "--infer-types", "--out-file", out, program])
        .write_stdin(input)
        .assert()
        .success();
    Command::cargo_bin("zawk")
        .unwrap()
        .args(["-iparquet", "{ print $0 }", out])
        .assert()
        .success()
        .stdout(concat!(
            r#"{"id":1,"name":"Jackie","age":48,"ok":true,"zip":"007"}"#,
            "\n",
            r#"{"id":2,"name":"Love","age":4.5,"ok":false,"zip":"123"}"#,
            "\n",
        ));
    // --infer-types only applies to -o jsonl and -o parquet.
    Command::cargo_bin("zawk")
        .unwrap()
        .args(["-ocsv", "--infer-types", "1"])
        .write_stdin(input)
        .assert()
        .failure();
}

#[test]
fn parquet_duplicate_columns() {
    // Repeated column names are renamed as DuckDB does (`a`, `a_1`, ...) by -i parquet, so each
    // column keeps its own values, and by -o jsonl, so no JSON key is repeated. `-o parquet`
    // renames them itself (`a_2`), so the file with duplicates is written with the parquet crate.
    use parquet::data_type::{ByteArray, ByteArrayType, Int64Type};
    use parquet::file::properties::WriterProperties;
    use parquet::file::writer::SerializedFileWriter;
    use parquet::schema::parser::parse_message_type;
    use std::sync::Arc;

    let tmpdir = tempdir().unwrap();
    let dup = tmpdir.path().join("dup.parquet");
    let schema = parse_message_type(
        "message m { required int64 a; required binary b (UTF8); \
         required binary a (UTF8); required binary a_1 (UTF8); }",
    )
    .unwrap();
    let mut writer = SerializedFileWriter::new(
        File::create(&dup).unwrap(),
        Arc::new(schema),
        Arc::new(WriterProperties::builder().build()),
    )
    .unwrap();
    let mut group = writer.next_row_group().unwrap();
    let mut col = group.next_column().unwrap().unwrap();
    col.typed::<Int64Type>().write_batch(&[1], None, None).unwrap();
    col.close().unwrap();
    for value in ["x", "10", "y"] {
        let mut col = group.next_column().unwrap().unwrap();
        col.typed::<ByteArrayType>()
            .write_batch(&[ByteArray::from(value)], None, None)
            .unwrap();
        col.close().unwrap();
    }
    group.close().unwrap();
    writer.close().unwrap();
    Command::cargo_bin("zawk")
        .unwrap()
        .args([
            "-iparquet",
            r#"{ print; print $1, $3, $4, NF, FI["a_1_1"] }"#,
            dup.to_str().unwrap(),
        ])
        .assert()
        .success()
        .stdout(concat!(
            r#"{"a":1,"b":"x","a_1":"10","a_1_1":"y"}"#,
            "\n",
            "1 10 y 4 4\n"
        ));

    // -o parquet keeps the first name and renames the others `a_2`, ..., skipping `a_1`.
    let out = tmpdir.path().join("renamed.parquet");
    let out = out.to_str().unwrap();
    Command::cargo_bin("zawk")
        .unwrap()
        .args(["-oparquet", "--out-file", out])
        .arg(r#"BEGIN { print "a:INT64", "b", "a", "a_1"; print 1, "x", 10, "y" }"#)
        .assert()
        .success();
    Command::cargo_bin("zawk")
        .unwrap()
        .args(["-iparquet", r#"{ print; print $1, $3, $4, NF }"#, out])
        .assert()
        .success()
        .stdout(concat!(
            r#"{"a":1,"b":"x","a_2":"10","a_1":"y"}"#,
            "\n",
            "1 10 y 4\n"
        ));

    Command::cargo_bin("zawk")
        .unwrap()
        .args(["-ojsonl", r#"BEGIN { print "a", "a"; print 1, 2 }"#])
        .assert()
        .success()
        .stdout(concat!(r#"{"a":"1","a_1":"2"}"#, "\n"));
}

#[test]
fn strftime_arguments() {
    // strftime(format, timestamp, utc), as in gawk, in both backends: the timestamp defaults to
    // the current time, negative timestamps are dates before 1970, the third argument formats in
    // UTC, an empty format is an empty string, and strftime() uses PROCINFO["strftime"].
    let prog = r#"BEGIN {
        print strftime("%Y-%m-%d %H", 0), strftime("%Y-%m-%d %H", 0, 1), strftime("%H", 0, "")
        print strftime("%Y-%m-%d", -86400, 1), "[" strftime("", 0) "]"
        print (strftime("%Y") == strftime("%Y", systime())), (index(strftime(), strftime("%Y")) > 0)
        PROCINFO["strftime"] = "%Y-%m-%d"; print strftime("") "|" (strftime() == strftime("%Y-%m-%d"))
    }"#;
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .env("TZ", "Asia/Shanghai")
            .arg(backend_arg)
            .arg(prog)
            .assert()
            .success()
            .stdout("1970-01-01 08 1970-01-01 00 08\n1969-12-31 []\n1 1\n|1\n");
    }
}

#[test]
fn strftime_min_timestamp_is_not_now() {
    // An explicit i64::MIN timestamp is out of range (an empty string, as in gawk), not the
    // current time: an omitted timestamp is a flag, not a reserved timestamp value.
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .arg(r#"{ print "[" strftime("%Y-%m-%d", $1) "]", "[" strftime("%Y-%m-%d", $1, 1) "]" }"#)
            .write_stdin("-9223372036854775808\n")
            .assert()
            .success()
            .stdout("[] []\n");
    }
}

#[test]
fn unicode_identifiers_and_hex() {
    // identifiers may contain multi-byte characters; hex() accepts strings shorter than "0x"
    let prog = r#"BEGIN { 变量 = 3; print 变量 + 1; print hex("5"), hex(""), hex("-"), hex("0x1f"), hex("-ff") }"#;
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .arg(prog)
            .assert()
            .success()
            .stdout("4\n5 0 0 31 -255\n");
    }
}

#[test]
fn return_outside_function() {
    for prog in ["BEGIN { return 1 }", "{ return }", "END { return }"] {
        let output = Command::cargo_bin("zawk")
            .unwrap()
            .arg(prog)
            .write_stdin("")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{}", prog);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("zawk: syntax error: `return' used outside function context"),
            "{}",
            stderr
        );
    }
}

#[test]
fn stdlib_invalid_input_warns() {
    // stdlib functions warn (once) and return an empty value instead of aborting
    let prog = r#"BEGIN {
        print "[" encode("hex-base64", "zz") "]", eval("1+"), "[" read_all("/nonexistent/zawk") "]"
        print "[" html_value("<p>x</p>", "[[[") "]", "[" xml_value("<a", "/a") "]", "[" json_value("{}", "$[") "]"
        print is("nope", "x"), length(sqlite_query(":memory:", "selec x"))
        a = rparse("a", "(b)?(a)"); print "[" a[1] "]" a[2]
    }"#;
    for backend_arg in BACKEND_ARGS {
        let output = Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .arg(prog)
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "[] 0 []\n[] [] []\n0 0\n[]a\n"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("zawk: warning: encode: hex-base64"),
            "{}",
            stderr
        );
    }
}

#[test]
fn func_keyword_alias() {
    // `func` is accepted as an alias of `function` (gawk, BWK awk)
    let prog = "func f(x){return x*2} function g(y){return f(y)+1} BEGIN{print f(2), g(3)}";
    for backend_arg in BACKEND_ARGS {
        let output = Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .arg(prog)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&output.stdout), "4 7\n");
    }
}

#[test]
fn function_name_space_before_paren() {
    // whitespace is allowed between the function name and `(` in a declaration
    let prog = "function f (a) {return a*2} func g\t(x, y){return x+y} BEGIN{print f(3), g(1, 2)}";
    for backend_arg in BACKEND_ARGS {
        let output = Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .arg(prog)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&output.stdout), "6 3\n");
    }
}

#[test]
fn input_file_operands() {
    // `-` is standard input, directories are skipped with a warning and empty operands are
    // skipped, as in gawk.
    let tmp = tempdir().unwrap();
    let hdr = tmp.path().join("hdr");
    File::create(&hdr).unwrap().write_all(b"h\n").unwrap();
    let hdr = hdr.to_str().unwrap();
    let dir = tmp.path().to_str().unwrap();
    for backend_arg in BACKEND_ARGS {
        for fs in ["-F ", "-F,", "-F::"] {
            let output = Command::cargo_bin("zawk")
                .unwrap()
                .args([
                    backend_arg,
                    fs,
                    "{print FILENAME == \"-\", $0} END{print NR}",
                    hdr,
                    dir,
                    "",
                    "-",
                ])
                .write_stdin("a\nb\n")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(
                String::from_utf8_lossy(&output.stdout),
                "0 h\n1 a\n1 b\n3\n"
            );
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                stderr.contains(&format!(
                    "zawk: warning: command line argument `{}' is a directory: skipped",
                    dir
                )),
                "{}",
                stderr
            );
        }
        let output = Command::cargo_bin("zawk")
            .unwrap()
            .args([
                backend_arg,
                "BEGIN{while ((getline l < \"-\") > 0) print \"got\", l}",
            ])
            .write_stdin("a\nb\n")
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&output.stdout), "got a\ngot b\n");
    }
}

#[test]
fn input_file_cannot_open() {
    for backend_arg in BACKEND_ARGS {
        let output = Command::cargo_bin("zawk")
            .unwrap()
            .args([backend_arg, "BEGIN{print \"begin\"} {print}", "nonexist"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2));
        assert_eq!(String::from_utf8_lossy(&output.stdout), "begin\n");
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            "zawk: fatal: cannot open file `nonexist' for reading: No such file or directory\n"
        );
    }
}

#[test]
fn empty_match_respects_utf8_boundaries() {
    let cases = [
        (
            r#"BEGIN{s="中文"; n=gsub(//, "-", s); print n, s}"#,
            "3 -中-文-\n",
        ),
        (
            r#"BEGIN{s="中文"; gsub(/x*/, "-", s); print s}"#,
            "-中-文-\n",
        ),
        (r#"BEGIN{print gensub(//, "-", "g", "中文")}"#, "-中-文-\n"),
        (r#"BEGIN{print gensub(//, "-", 2, "中文")}"#, "中-文\n"),
        (r#"BEGIN{print gensub(/^a/, "X", 2, "aaa")}"#, "aaa\n"),
        (
            r#"BEGIN{print gensub(/\<a/, "X", 2, "aaa ab")}"#,
            "aaa Xb\n",
        ),
    ];
    for backend_arg in BACKEND_ARGS {
        for (prog, expected) in cases {
            let output = Command::cargo_bin("zawk")
                .unwrap()
                .args([backend_arg, prog])
                .output()
                .unwrap();
            assert_eq!(
                String::from_utf8_lossy(&output.stdout),
                expected,
                "{} {}",
                backend_arg,
                prog
            );
        }
    }
}

#[test]
fn gensub_unmatched_and_missing_groups() {
    for backend_arg in BACKEND_ARGS {
        // An optional group that did not participate is silently replaced by "" (as in gawk).
        let output = Command::cargo_bin("zawk")
            .unwrap()
            .args([
                backend_arg,
                r#"BEGIN{print gensub(/(a)(b)?/, "<\\2>", "g", "ab a")}"#,
            ])
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "<b> <>\n",
            "{}",
            backend_arg
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            "",
            "{}",
            backend_arg
        );

        // A group the regex does not have is also replaced by "", with a single notice.
        let output = Command::cargo_bin("zawk")
            .unwrap()
            .args([backend_arg, r#"{print gensub(/(a)/, "<\\3\\1>", "g")}"#])
            .write_stdin("a\na\na\n")
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "<a>\n<a>\n<a>\n",
            "{}",
            backend_arg
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            stderr.matches("nonexistent group").count(),
            1,
            "{} {}",
            backend_arg,
            stderr
        );
    }
}

#[test]
fn extension_functions_reject_invalid_args_without_panic() {
    let cases = [
        (r#"BEGIN{print mask("é")}"#, "*\n"),
        (r#"BEGIN{print mask("中文")}"#, "**\n"),
        (r#"BEGIN{print mask("1234")}"#, "****\n"),
        (r#"BEGIN{print mask("secret")}"#, "s****t\n"),
        (r#"BEGIN{print mask("13800138000")}"#, "13*******00\n"),
        (
            r#"BEGIN{print mask("abc@example.com")}"#,
            "abc*********com\n",
        ),
        (r#"BEGIN{print mask("中文字符串")}"#, "中***串\n"),
        (
            r#"BEGIN{print truncate("中文字符串", 4, "..")}"#,
            "中文..\n",
        ),
        (r#"BEGIN{print truncate("abcdef", 1, "...")}"#, "a\n"),
        (r#"BEGIN{print truncate("abcdef", 5, "..")}"#, "abc..\n"),
        (r#"BEGIN{print "[" repeat("a", -1) "]"}"#, "[]\n"),
        (r#"BEGIN{print "[" pad("a", -5, "*") "]"}"#, "[a]\n"),
        (r#"BEGIN{print "[" mkpass(-1) "]"}"#, "[]\n"),
    ];
    for backend_arg in BACKEND_ARGS {
        for (prog, expected) in cases {
            let output = Command::cargo_bin("zawk")
                .unwrap()
                .args([backend_arg, prog])
                .output()
                .unwrap();
            assert_eq!(
                String::from_utf8_lossy(&output.stdout),
                expected,
                "{} {}",
                backend_arg,
                prog
            );
        }
    }
}

#[test]
fn error_messages_are_gawk_style() {
    // (program, exit code, expected parts of stderr)
    let cases: &[(&str, i32, &[&str])] = &[
        (
            r#"BEGIN { undefined_fn() }"#,
            2,
            &[
                r#"zawk: fatal: line 1, column 9: Call to unknown function "undefined_fn""#,
                "    BEGIN { undefined_fn() }\n            ^\n",
            ],
        ),
        (
            r#"BEGIN { x = assert(1, "m") }"#,
            2,
            &[
                "zawk: fatal: line 1, column 13: `assert` is a statement, it can't be used in an expression",
            ],
        ),
        (
            r#"BEGIN { x = assert_eq(1, 1) }"#,
            2,
            &[
                "zawk: fatal: line 1, column 13: `assert_eq` is a statement, it can't be used in an expression",
            ],
        ),
        // Only arrays with integer keys can be converted to CSV.
        (
            r#"BEGIN { a["k"] = "v"; print to_csv(a) }"#,
            2,
            &[
                "zawk: fatal: line 1, column 29: to_csv: argument 1 must be an array with integer keys (a[1], a[2], ...)",
            ],
        ),
        (
            r#"BEGIN { x = -1; $x = 1 }"#,
            2,
            &["zawk: fatal: line 1, column 17: attempt to access field -1"],
        ),
        (
            r#"BEGIN { a[1][2] = 1 }"#,
            2,
            &["zawk: fatal: arrays of arrays such as `a[i][j]` are not supported"],
        ),
        (
            r#"BEGIN { if (1) { }}}"#,
            1,
            &[
                "zawk: syntax error at line 1, column 20: unexpected `}`\n",
                "    BEGIN { if (1) { }}}\n                       ^\n",
            ],
        ),
        // An error at the end of a line is reported on that line.
        (
            "BEGIN {\n  print 1 +\n}",
            1,
            &["zawk: syntax error at line 2, column 12: unexpected newline\n      print 1 +\n"],
        ),
        // Invalid regex literals are syntax errors, as in gawk.
        (
            r#"$0 ~ /a(b/"#,
            1,
            &["zawk: syntax error at line 1, column 6: invalid regex /a(b/: unclosed group"],
        ),
        // A bare `"` inside an f-string placeholder ends the f-string, leaving the `{` unclosed.
        (
            r#"BEGIN { print f"{name ?? "Guest"}" }"#,
            1,
            &[
                "zawk: syntax error at line 1, column 17: unclosed `{` in f-string: write `{{` for a literal `{`, and use \\\" for quotes inside a placeholder",
            ],
        ),
        (
            r#"BEGIN { x = 1; print f"{x" }"#,
            1,
            &["unclosed `{` in f-string"],
        ),
        // Invalid switch statements, as in gawk.
        (
            "BEGIN { switch (x) { case 1: break; case \"1\": break } }",
            1,
            &["zawk: syntax error at line 1, column 37: duplicate case values in switch body: 1"],
        ),
        (
            "BEGIN { switch (x) { case 1:\ncase 1.0: break } }",
            1,
            &["zawk: syntax error at line 2, column 1: duplicate case values in switch body: 1"],
        ),
        (
            "BEGIN { switch (x) { default: break; default: break } }",
            1,
            &[
                "zawk: syntax error at line 1, column 38: duplicate `default' detected in switch body",
            ],
        ),
        (
            "BEGIN { switch (x) { case y: break } }",
            1,
            &["zawk: syntax error at line 1, column 27: unexpected `y`"],
        ),
        (
            "BEGIN { switch (x) { case 1: continue } }",
            1,
            &["zawk: syntax error: `continue' is not allowed outside a loop"],
        ),
        (
            "{ switch ($1) { default: continue } }",
            1,
            &["zawk: syntax error: `continue' is not allowed outside a loop"],
        ),
        (
            "BEGIN { switch (x) { } break }",
            1,
            &["zawk: syntax error: `break' is not allowed outside a loop or switch"],
        ),
        // Dynamic regexes fail when they are used.
        (
            r#"BEGIN { r = "("; print ("x" ~ r) }"#,
            2,
            &["zawk: fatal: line 1, column 18: invalid regex /(/: unclosed group\n"],
        ),
        // An invalid string constant used as a regex is reported at the string.
        (
            r#"BEGIN { x = "abc" ~ "["; print x }"#,
            2,
            &["zawk: fatal: line 1, column 21: invalid regex /[/: unbalanced [\n"],
        ),
        (
            r#"BEGIN { s = "a"; gsub("a{2,1}", "x", s) }"#,
            2,
            &[
                "zawk: fatal: line 1, column 23: invalid regex /a{2,1}/: invalid repetition count range, the start must be <= the end\n",
            ],
        ),
    ];
    for backend_arg in BACKEND_ARGS {
        for (prog, code, parts) in cases {
            let output = Command::cargo_bin("zawk")
                .unwrap()
                .env_remove("ZAWK_DEBUG")
                .arg(String::from(*backend_arg))
                .arg(String::from(*prog))
                .output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(
                output.status.code(),
                Some(*code),
                "{} {}: {}",
                backend_arg,
                prog,
                stderr
            );
            // Locations in the zawk sources are only reported by debug builds.
            let stderr = if cfg!(debug_assertions) {
                strip_source_locations(&stderr)
            } else {
                assert!(
                    !stderr.contains("[src/"),
                    "{} {}: {}",
                    backend_arg,
                    prog,
                    stderr
                );
                stderr.to_string()
            };
            for part in *parts {
                assert!(
                    stderr.contains(part),
                    "{} {}: {}",
                    backend_arg,
                    prog,
                    stderr
                );
            }
        }
    }
}

#[test]
fn static_errors_have_locations() {
    // Errors found after parsing (unknown functions, argument counts, arrays used as scalars) are
    // reported like syntax errors: `file:line:column` for `-f` files, then the line and a caret.
    let tmpdir = tempdir().unwrap();
    let write = |name: &str, text: &str| {
        let path = tmpdir.path().join(name);
        std::fs::write(&path, text).unwrap();
        path.into_os_string().into_string().unwrap()
    };
    let ok = write("ok.awk", "BEGIN { x = 1 }\n");
    let split = write(
        "split.awk",
        "BEGIN {\n  n = split(s, arr, \" \", x, y)\n}\n",
    );
    let substr = write("substr.awk", "BEGIN {\n\tx = substr(\"abc\")\n}\n");
    let array = write("array.awk", "BEGIN {\n  a[1] = 1\n  print a\n}\n");
    let scalar = write("scalar.awk", "BEGIN {\n  x = 1\n  x[1] = 2\n}\n");
    let param = write(
        "param.awk",
        "function f(a) {\n  return a + 1\n}\nBEGIN { z[1]; f(z) }\n",
    );
    let unknown = write("unknown.awk", "BEGIN {\n  print 1\n  undefined_fn(1)\n}\n");
    let syntax = write("syntax.awk", "BEGIN {\n  print 1 +\n}\n");
    let cases: Vec<(Vec<&str>, i32, String)> = vec![
        (
            vec!["-f", &split],
            2,
            format!(
                "zawk: fatal: {}:2:7: function `split` expects 2 to 4 arguments, got 5\n      n = split(s, arr, \" \", x, y)\n          ^\n",
                split
            ),
        ),
        (
            vec!["-f", &substr],
            2,
            format!(
                "zawk: fatal: {}:2:6: function `substr` expects 2 or 3 arguments, got 1\n    \tx = substr(\"abc\")\n    \t    ^\n",
                substr
            ),
        ),
        (
            vec!["-f", &array],
            2,
            format!("zawk: fatal: {}:3:9: attempt to use array `a` in a scalar context\n      print a\n            ^\n", array),
        ),
        (
            vec!["-f", &scalar],
            2,
            format!("zawk: fatal: {}:3:3: attempt to use scalar `x` as an array\n", scalar),
        ),
        (
            vec!["-f", &param],
            2,
            format!(
                "zawk: fatal: {}:2:10: attempt to use array `a` (parameter of function `f`) in a scalar context\n",
                param
            ),
        ),
        // Lines count from the start of the file the error is in.
        (
            vec!["-f", &ok, "-f", &unknown],
            2,
            format!("zawk: fatal: {}:3:3: Call to unknown function \"undefined_fn\"\n", unknown),
        ),
        (
            vec!["-f", &ok, "-f", &syntax],
            1,
            format!("zawk: syntax error at {}:2:12: unexpected newline\n", syntax),
        ),
        // With other sources, `-e` sources are named `-e#N`, counting `-e` options only.
        (
            vec!["-e", "BEGIN { x = 1 }", "-e", "BEGIN { x[1] = 2 }"],
            2,
            "zawk: fatal: -e#2:1:9: attempt to use scalar `x` as an array\n".into(),
        ),
        (
            vec!["-f", &ok, "-e", "BEGIN { print 1 +\n}"],
            1,
            "zawk: syntax error at -e#1:1:18: unexpected newline\n".into(),
        ),
        (
            vec!["-e", "BEGIN { undefined_fn() }"],
            2,
            "zawk: fatal: line 1, column 9: Call to unknown function \"undefined_fn\"\n".into(),
        ),
        (
            vec!["BEGIN { print length(1, 2) }"],
            2,
            "zawk: fatal: line 1, column 15: function `length` expects 0 or 1 argument, got 2\n".into(),
        ),
        (
            vec!["BEGIN { sub(/a/) }"],
            2,
            "zawk: fatal: line 1, column 9: function `sub` expects 2 or 3 arguments, got 1\n".into(),
        ),
        (
            vec!["BEGIN { print mktime() }"],
            2,
            "zawk: fatal: line 1, column 15: function `mktime` expects 1 to 3 arguments, got 0\n".into(),
        ),
        (
            vec!["BEGIN { print mktime(1, 2, 3, 4) }"],
            2,
            "zawk: fatal: line 1, column 15: function `mktime` expects 1 to 3 arguments, got 4\n".into(),
        ),
        (
            vec!["BEGIN { print seq(3) + 1 }"],
            2,
            "zawk: fatal: line 1, column 15: attempt to use array returned by `seq()` in a scalar context\n".into(),
        ),
        (
            vec!["BEGIN { a[1] = 1; if (1 < a) print \"y\" }"],
            2,
            "zawk: fatal: line 1, column 27: attempt to use array `a` in a scalar context\n".into(),
        ),
        (
            vec!["BEGIN { a[1] = 1; print a == 1 }"],
            2,
            "zawk: fatal: line 1, column 25: attempt to use array `a` in a scalar context\n".into(),
        ),
        (
            vec!["BEGIN { a[1] = 1; print a != 1 }"],
            2,
            "zawk: fatal: line 1, column 25: attempt to use array `a` in a scalar context\n".into(),
        ),
        (
            vec!["BEGIN { a[1] = 1; print !a }"],
            2,
            "zawk: fatal: line 1, column 26: attempt to use array `a` in a scalar context\n".into(),
        ),
    ];
    for backend_arg in BACKEND_ARGS {
        for (args, code, expected) in &cases {
            let output = Command::cargo_bin("zawk")
                .unwrap()
                .env_remove("ZAWK_DEBUG")
                .arg(String::from(*backend_arg))
                .args(args)
                .output()
                .unwrap();
            let stderr = strip_source_locations(&String::from_utf8_lossy(&output.stderr));
            assert_eq!(
                output.status.code(),
                Some(*code),
                "{} {:?}: {}",
                backend_arg,
                args,
                stderr
            );
            assert!(
                stderr.starts_with(expected.as_str()),
                "{} {:?}: {}",
                backend_arg,
                args,
                stderr
            );
        }
    }
}

/// Removes the `[src/file.rs:1:2] ` prefixes of error messages.
fn strip_source_locations(s: &str) -> String {
    let mut res = String::new();
    let mut rest = s;
    while let Some(i) = rest.find("[src/") {
        res.push_str(&rest[..i]);
        rest = match rest[i..].find("] ") {
            Some(j) => &rest[i + j + 2..],
            None => &rest[i..],
        };
    }
    res.push_str(rest);
    res
}

// Run `prog` with each backend and check that it fails with exit code 2 and a stderr containing
// `expected`.
fn assert_fatal(prog: &str, expected: &str) {
    for backend_arg in BACKEND_ARGS {
        let output = Command::cargo_bin("zawk")
            .unwrap()
            .arg(String::from(*backend_arg))
            .arg(prog)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.code(),
            Some(2),
            "{} {}: {}",
            backend_arg,
            prog,
            stderr
        );
        assert!(
            stderr.contains(expected),
            "{} {}: {}",
            backend_arg,
            prog,
            stderr
        );
    }
}

#[test]
fn deep_recursion() {
    // The cranelift backend recurses on the native stack: programs run on a large stack, and
    // running out of it is a fatal error rather than an abort.
    let rec = "function rec(n) { if (n == 0) return 0; return 1 + rec(n - 1) }";
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(String::from(*backend_arg))
            .arg(format!("{} BEGIN {{ print rec(1000000) }}", rec))
            .assert()
            .success()
            .stdout("1000000\n");
    }
    // The interpreter keeps its call stack on the heap, limited to the same memory budget.
    for backend_arg in ["-Bcranelift", "-Binterp"] {
        let output = Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .arg(format!(
                r#"{} BEGIN {{ print "start"; print rec(100000000) }}"#,
                rec
            ))
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{}", backend_arg);
        assert_eq!(String::from_utf8_lossy(&output.stdout), "start\n");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("function call nesting too deep"),
            "{}",
            stderr
        );
    }
}

#[test]
fn printf_width_and_precision_limits() {
    assert_fatal(
        r#"BEGIN { printf "%999999999999d", 1 }"#,
        "field width 999999999999 is too large",
    );
    assert_fatal(
        r#"BEGIN { printf "%*d", 2^40, 1 }"#,
        "field width 1099511627776 is too large",
    );
    assert_fatal(
        r#"BEGIN { x = sprintf("%-*s", 2^40, "a") }"#,
        "is too large",
    );
    assert_fatal(
        r#"BEGIN { printf "%.999999999999f", 1 }"#,
        "precision 999999999999 is too large",
    );
    // A string precision only truncates.
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(String::from(*backend_arg))
            .arg(r#"BEGIN { printf "%.999999999999s|%5s|\n", "abc", "x" }"#)
            .assert()
            .success()
            .stdout("abc|    x|\n");
    }
}

#[test]
fn stdlib_result_size_limits() {
    assert_fatal(
        r#"BEGIN { x = repeat("ab", 1e12) }"#,
        "repeat: result length 2000000000000 is too large",
    );
    assert_fatal(
        r#"BEGIN { x = pad_end("a", 1e12, "*") }"#,
        "pad_end: length 1000000000000 is too large",
    );
    assert_fatal(
        r#"BEGIN { x = pad_start("a", 1e12, "*") }"#,
        "pad_start: length",
    );
    assert_fatal(r#"BEGIN { x = pad("a", 1e12, "*") }"#, "pad: length");
    // Lengths and counts are shown as integers, not as f64 (`9223372036854776000`).
    assert_fatal(
        r#"BEGIN { x = pad("a", 9223372036854775807) }"#,
        "pad: length 9223372036854775807 is too large",
    );
    assert_fatal(
        r#"BEGIN { a = seq(1, 1, 1e20) }"#,
        "seq: element count 100000000000000081920 is too large",
    );
    assert_fatal(
        r#"BEGIN { a = seq(1, 1, 1e12) }"#,
        "seq: element count 1000000000000 is too large",
    );
    assert_fatal(
        r#"BEGIN { a = seq(1, 0, 10) }"#,
        "seq: step must not be zero, got 0",
    );
    assert_fatal(
        r#"BEGIN { a = seq(1e17, 1, 1e17+10) }"#,
        "seq: step 1 is too small to change start",
    );
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(String::from(*backend_arg))
            .arg(r#"BEGIN { a = seq(0, 0.1, 0.3); b = seq(0, 0.1, 1); c = seq(1e308, 1e308); printf "%d %.17g %d %.17g %d\n", length(a), a[4], length(b), b[11], length(c) }"#)
            .assert()
            .success()
            .stdout("4 0.29999999999999999 11 1 1\n");
    }
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(String::from(*backend_arg))
            .arg(r#"BEGIN { a = seq(10, 1, 1); print length(repeat("ab", 3)), pad_end("a", 3, "*"), length(a) }"#)
            .assert()
            .success()
            .stdout("6 a** 0\n");
    }
}

#[test]
fn stdlib_failures_return_empty_with_warning() {
    let prog = r#"BEGIN { print "[" decode("base64", "!!!") "][" encode("nosuch", "x") "][" fend("1/0") "][" eval("1+") "][" digest("nosuch", "x") "]";
                 print decode("base64", encode("base64", "hi")), fend("1+2") }"#;
    for backend_arg in BACKEND_ARGS {
        let output = Command::cargo_bin("zawk")
            .unwrap()
            .arg(String::from(*backend_arg))
            .arg(prog)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{}: {}", backend_arg, stderr);
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "[][][][0][]\nhi 3\n",
            "{}",
            backend_arg
        );
        for expected in [
            "zawk: warning: decode: base64:",
            r#"zawk: warning: encode: unsupported format "nosuch""#,
            r#"zawk: warning: fend: "1/0": division by zero"#,
            r#"zawk: warning: eval: "1+":"#,
            r#"zawk: warning: digest: unsupported algorithm "nosuch""#,
        ] {
            assert!(stderr.contains(expected), "{}: {}", backend_arg, stderr);
        }
    }
}

#[test]
fn decimal_functions_are_exact() {
    let prog = r#"BEGIN {
        print dec_add("0.1", "0.2"), dec_sub("1.00", "0.99"), dec_mul("19.99", 3), dec_mul("1.10", "1.10")
        print dec_div(10, 4), dec_div(10, 3, 2), dec_div(2, 3, 2, "down")
        print dec_round("2.675", 2), dec_round("2.665", 2, "half_even"), dec_round(3, 2), dec_round("1250", -2)
        print dec_format("1234567.5", 2), dec_format("-1234"), dec_add("1,234.50", "1_000")
        print dec_cmp("11", "5"), dec_cmp("1.10", "1.1"), dec_cmp("-1", "0")
    }
    { t[$1] = dec_add(t[$1], $2) }
    END { print t["a"], t["b"] }"#;
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(String::from(*backend_arg))
            .arg("-F,")
            .arg(prog)
            .write_stdin("a,0.10\nb,0.20\na,0.20\na,1e1\n")
            .assert()
            .success()
            .stdout(
                "0.3 0.01 59.97 1.2100\n\
                 2.5 3.33 0.66\n\
                 2.68 2.66 3.00 1300\n\
                 1,234,567.50 -1,234 2234.50\n\
                 1 0 -1\n\
                 10.30 0.20\n",
            );
    }
}

#[test]
fn decimal_division_rounds_once_at_the_requested_scale() {
    let prog = r#"BEGIN {
        below = "0.4999999999999999999999999999"
        above = "0.5000000000000000000000000001"
        print dec_div(below, 2, 1), dec_div(below, -2, 1), dec_div("-" below, -2, 1)
        split("half_up half_even half_down up down ceil floor", modes, " ")
        for (i = 1; i <= 7; i++) {
            mode = modes[i]
            print dec_div(below, 2, 1, mode), dec_div("-" below, 2, 1, mode), dec_div(above, 2, 1, mode), dec_div("-" above, 2, 1, mode), dec_div("0.5", 2, 1, mode), dec_div("-0.5", 2, 1, mode)
        }
        print dec_div("249.99999999999999999999999999", 2, -1), dec_div("-249.99999999999999999999999999", 2, -1), dec_div(250, 2, -1), dec_div("250.00000000000000000000000001", 2, -1)
        print dec_div("1e-28", "1e28", 28, "up"), dec_div("-1e-28", "1e28", 28, "floor"), dec_div("-1e-28", "1e28", 28, "ceil")
        print dec_div(1, "1e-28", -28), dec_div("1e-28", "1e28", -28, "up"), dec_div(0, -2, 2, "floor"), dec_div(1, 8, 3, "up")
    }"#;
    for backend_arg in BACKEND_ARGS {
        for optimization in ["0", "3"] {
            Command::cargo_bin("zawk")
                .unwrap()
                .arg(*backend_arg)
                .args(["-O", optimization])
                .arg(prog)
                .assert()
                .success()
                .stdout(
                    "0.2 -0.2 0.2\n\
                     0.2 -0.2 0.3 -0.3 0.3 -0.3\n\
                     0.2 -0.2 0.3 -0.3 0.2 -0.2\n\
                     0.2 -0.2 0.3 -0.3 0.2 -0.2\n\
                     0.3 -0.3 0.3 -0.3 0.3 -0.3\n\
                     0.2 -0.2 0.2 -0.2 0.2 -0.2\n\
                     0.3 -0.2 0.3 -0.2 0.3 -0.2\n\
                     0.2 -0.3 0.2 -0.3 0.2 -0.3\n\
                     120 -120 130 130\n\
                     0.0000000000000000000000000001 -0.0000000000000000000000000001 0.0000000000000000000000000000\n\
                     10000000000000000000000000000 10000000000000000000000000000 0.00 0.125\n",
                )
                .stderr("");
        }
    }
}

#[test]
fn decimal_float_arguments_keep_all_digits() {
    // A float argument is converted to its shortest round-trip text, not with CONVFMT (`%.6g`),
    // also when the variable may be uninitialized (`x` is "" then) or CONVFMT is changed.
    let prog = r#"BEGIN {
        x = 1234567.891; print dec_add(x, 0), dec_add(0.1, 0.2), dec_mul(1e-7, 1), dec_add(2^53, 1)
        print dec_add(u, 1), dec_add(a["k"], 0.25), dec_cmp(x, "1234567.891"), x
        CONVFMT = "%.2f"; print dec_add(x, 0), x ""
    }
    { t = dec_add(t, $1 * 1) }
    END { print t }"#;
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(String::from(*backend_arg))
            .arg(prog)
            .write_stdin("1234567.89\n0.01\n")
            .assert()
            .success()
            .stdout(
                "1234567.891 0.3 0.0000001 9007199254740993\n\
                 1 0.25 0 1.23457e+06\n\
                 1234567.891 1234567.89\n\
                 1234567.90\n",
            );
    }
}

#[test]
fn kv_put_value_keeps_all_digits() {
    // The value is data: all its digits, not CONVFMT's `1.23457e+06`. A key stays CONVFMT text, as
    // an array subscript does, so the same number finds it again.
    let home = tempdir().unwrap();
    let prog = r#"BEGIN {
        kv_put("ns", 0.1, 1234567.89); kv_put("ns", 1234567.89, "v")
        print kv_get("ns", 0.1), kv_get("ns", "0.1"), kv_get("ns", 1234567.89), kv_get("ns", "1.23457e+06")
        kv_clear("ns")
    }"#;
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .env("HOME", home.path())
            .arg(String::from(*backend_arg))
            .arg(prog)
            .assert()
            .success()
            .stdout("1234567.89 1234567.89 v v\n");
    }
}

#[test]
fn decimal_failures_return_empty_with_warning() {
    let prog = r#"BEGIN { ERRNO = ""; print "[" dec_div(1, 0) "][" dec_add("abc", 1) "][" dec_round(1, 2, "nearest") "][" dec_cmp("x", 1) "]"; print (ERRNO != "") }"#;
    for backend_arg in BACKEND_ARGS {
        let output = Command::cargo_bin("zawk")
            .unwrap()
            .arg(String::from(*backend_arg))
            .arg(prog)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{}: {}", backend_arg, stderr);
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "[][][][0]\n1\n",
            "{}",
            backend_arg
        );
        for expected in [
            r#"zawk: warning: dec_div: division by zero: "1" / "0""#,
            r#"zawk: warning: dec_add: invalid decimal "abc""#,
            r#"zawk: warning: dec_round: invalid rounding mode "nearest""#,
            r#"zawk: warning: dec_cmp: invalid decimal "x""#,
        ] {
            assert!(stderr.contains(expected), "{}: {}", backend_arg, stderr);
        }
    }
    assert_fatal(
        "BEGIN { print dec_add(1) }",
        "function `dec_add` expects 2 arguments, got 1",
    );
    assert_fatal(
        "BEGIN { print dec_round(1, 2, \"down\", 4) }",
        "function `dec_round` expects 1 to 3 arguments, got 4",
    );
}

#[test]
fn array_scalar_errors_name_the_variable() {
    assert_fatal(
        "function f(a) { return a + 1 } BEGIN { x[1] = 1; f(x) }",
        "attempt to use array `a` (parameter of function `f`) in a scalar context",
    );
    assert_fatal(
        "function g(a) { return a[1] } BEGIN { print g(1) }",
        "attempt to use scalar `a` (parameter of function `g`) as an array",
    );
    assert_fatal(
        "BEGIN { x[1] = 1; print x }",
        "attempt to use array `x` in a scalar context",
    );
    assert_fatal(
        "BEGIN { x = 1; x[1] = 2 }",
        "attempt to use scalar `x` as an array",
    );
    // Assigning a scalar to an array variable.
    assert_fatal(
        "BEGIN { x[1] = 1; x = 2; print x }",
        "attempt to use array `x` in a scalar context",
    );
    assert_fatal(
        r#"BEGIN { split("a", x); y = "s"; x = y }"#,
        "attempt to use array `x` in a scalar context",
    );
    assert_fatal(
        "function f(a) { a[1] = 1; a = 3 } BEGIN { f(z) }",
        "attempt to use array `a` (parameter of function `f`) in a scalar context",
    );
    assert_fatal(
        "BEGIN { print seq(1, 10) }",
        "attempt to use array returned by `seq()` in a scalar context",
    );
    assert_fatal(
        r#"BEGIN { print from_json("{bad") }"#,
        "attempt to use array returned by `from_json()` in a scalar context",
    );
    assert_fatal(
        "BEGIN { a[1][2] = 3 }",
        "arrays of arrays such as `a[i][j]` are not supported",
    );
    // Reported as a syntax error, with exit code 1, as in gawk.
    for backend_arg in BACKEND_ARGS {
        let output = Command::cargo_bin("zawk")
            .unwrap()
            .arg(String::from(*backend_arg))
            .arg("BEGIN { print 2--1 }")
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{}: {}", backend_arg, stderr);
        assert!(
            stderr.contains("zawk: syntax error: the operand of `--` must be a variable, an array element or a field"),
            "{}: {}",
            backend_arg,
            stderr
        );
    }
}

#[test]
fn builtin_variable_and_array_argument_errors_are_located() {
    assert_fatal(
        "BEGIN { ARGV = 1 }",
        "line 1, column 9: attempt to use array `ARGV` in a scalar context",
    );
    assert_fatal(
        "BEGIN { NR[1] = 2 }",
        "line 1, column 9: attempt to use scalar `NR` as an array",
    );
    assert_fatal(
        "BEGIN { for (k in NF) n++ }",
        "line 1, column 19: attempt to use scalar `NF` as an array",
    );
    // The SQL functions only constrain the key type of their parameter array: `k` keeps its
    // numeric values (`map[str]int`), and only its string keys are an error.
    assert_fatal(
        r#"BEGIN { k["a"] = 5; sqlite_execute("t.db", "insert into t values(?)", k) }"#,
        "line 1, column 21: sqlite_execute: argument 3 must be an array with integer keys (a[1], a[2], ...) \
         of type map[int]str, but array `k` has type map[str]int",
    );
    // A scalar passed to an array parameter of a builtin: the message names the argument.
    assert_fatal(
        r#"BEGIN { r = sqlite_query("db", "select ?", 30); print r[1] }"#,
        "line 1, column 13: sqlite_query: argument 3 must be an array, but a scalar value is given",
    );
    assert_fatal(
        r#"BEGIN { x = split("a b", 5) }"#,
        "line 1, column 13: split: argument 2 must be an array, but a scalar value is given",
    );
    assert_fatal(
        r#"BEGIN { y = 3; x = split("a b", y) }"#,
        "line 1, column 20: split: argument 2 must be an array, but `y` is a scalar",
    );
    // The error points at the offending call, not at the first call of the builtin.
    assert_fatal(
        "BEGIN {\n x = split(\"a\", arr)\n y = 1\n z = split(\"b\", \"c\")\n}",
        "line 4, column 6: split: argument 2 must be an array, but a scalar value is given",
    );
    assert_fatal(
        "BEGIN {\n k[1] = 1; x = to_csv(k)\n s[\"a\"] = 1; y = to_csv(s)\n}",
        "line 3, column 18: to_csv: argument 1 must be an array with integer keys",
    );
    assert_fatal(
        "BEGIN { n = asorti(3, b) }",
        "line 1, column 13: asorti: argument 1 must be an array, but a scalar value is given",
    );
    assert_fatal(
        r#"function f(a) { return split("a b", a) } BEGIN { print f(1) }"#,
        "split: argument 2 must be an array, but `a` (parameter of function `f`) is a scalar",
    );
    // A for-in loop variable cannot be a builtin array: reported as a syntax error.
    for prog in [
        "BEGIN { x[1] = 1; for (k, ARGV in x) n++ }",
        "BEGIN { x[1] = 1; for (ENVIRON in x) n++ }",
    ] {
        let output = Command::cargo_bin("zawk")
            .unwrap()
            .arg(prog)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{}: {}", prog, stderr);
        assert!(
            stderr.contains("line 1, column 19: attempt to use array `"),
            "{}: {}",
            prog,
            stderr
        );
    }
}

#[test]
fn udf_array_params_of_different_types() {
    // Each call gets its own instance of `dump`, even when the arrays come from builtins whose
    // results are typed only while inferring types.
    let prog = r#"function dump(arr, k) { for (k in arr) print k } BEGIN { dump(from_json("{\"q\":1}")); dump(lines("a")) }"#;
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .arg(prog)
            .assert()
            .stdout("q\n1\n");
    }
    let prog = r#"function fill(a) { a[1] = "x" } BEGIN { fill(m); for (k in m) print k, m[k] }"#;
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .arg(prog)
            .assert()
            .stdout("1 x\n");
    }
    // An untyped variable passed to `_join` is an empty array.
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .arg(r#"BEGIN { print "[" _join(e) "]" }"#)
            .assert()
            .stdout("[]\n");
    }
    assert_fatal(
        "BEGIN { print _join(5) }",
        "line 1, column 15: _join: argument 1 must be an array, but a scalar value is given",
    );
    assert_fatal(
        r#"BEGIN { x["a"] = 1; print _join(x) }"#,
        "line 1, column 27: _join: argument 1 must be an array with integer keys",
    );
    // A literal used as an array: reported as a syntax error.
    for (prog, what) in [
        ("BEGIN { delete 5 }", "`delete`"),
        ("BEGIN { delete 5[1] }", "`delete`"),
        ("BEGIN { for (k in 5) print k }", "`for (k in arr)`"),
    ] {
        let output = Command::cargo_bin("zawk")
            .unwrap()
            .arg(prog)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{}: {}", prog, stderr);
        let expected = format!(
            "line 1, column 9: attempt to use a scalar value as an array: {} expects an array",
            what
        );
        assert!(stderr.contains(&expected), "{}: {}", prog, stderr);
    }
}

#[test]
fn functions_subcommand_lists_builtins() {
    let out = Command::cargo_bin("zawk")
        .unwrap()
        .args(["functions", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let docs: Vec<serde_json::Value> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let trim = docs.iter().find(|f| f["name"] == "trim").unwrap();
    assert_eq!(trim["returns"], "str");
    assert_eq!(trim["params"][0]["optional"], false);
    assert_eq!(trim["params"][1]["name"], "chars");
    assert_eq!(trim["params"][1]["optional"], true);
    // Every example compiles: it is guarded by a condition that is false at runtime, so that
    // functions using the network, databases, ... are not called.
    let mut failures = vec![];
    for f in docs {
        let example = f["example"].as_str().unwrap();
        let prog = format!("BEGIN {{ if (ARGC > 100) {{ {} }} }}", example);
        let out = Command::cargo_bin("zawk")
            .unwrap()
            .arg("-Binterp")
            .arg(&prog)
            .output()
            .unwrap();
        if !out.status.success() {
            failures.push(format!(
                "{}: {}",
                example,
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "examples that do not compile:\n{}",
        failures.join("\n")
    );
    let out = Command::cargo_bin("zawk")
        .unwrap()
        .args(["functions", "Bitwise"])
        .output()
        .unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.starts_with("# Bitwise\n") && text.contains("xor(a: int, b: int) -> int"));
}

// Builtins with side effects run when their result is unused, and pure expressions used as
// statements compile.
#[test]
fn builtins_as_statements() {
    let prog = r#"BEGIN {
        bf_icontains("b"); print bf_contains("b"), bf_contains("c"), bf_icontains("b")
        !x; -x; +x; $1
        if (ARGC > 100) {
            http_get("http://127.0.0.1:9/"); http_post("http://127.0.0.1:9/", "x")
            r = http_get("http://127.0.0.1:9/"); print r["status"], http_post("http://127.0.0.1:9/")["status"]
            sqlite_execute("a.db", "delete from t"); sqlite_query("a.db", "select 1")
            jev($0, "q"); bf_icontains("d")
        }
        print "ok"
    }"#;
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(*backend_arg)
            .arg(prog)
            .assert()
            .success()
            .stdout("1 0 1\nok\n");
    }
}

// A response body cut off after the headers is a failure (status 0, a warning, ERRNO set), not an empty success.
#[test]
fn http_truncated_body_sets_errno() {
    use std::io::Read;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let _ = stream.read(&mut [0u8; 65536]);
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\npartial");
        }
    });
    let prog = format!(
        r#"BEGIN {{
        r = http_get("{url}"); print r["status"], "[" r["text"] "]", (ERRNO ~ /^http_get: .*failed to read response body/)
        ERRNO = ""; p = http_post("{url}", "x"); print p["status"], (ERRNO ~ /^http_post: .*failed to read response body/)
    }}"#
    );
    for backend_arg in BACKEND_ARGS {
        let output = Command::cargo_bin("zawk")
            .unwrap()
            .arg(*backend_arg)
            .arg(&prog)
            .assert()
            .success()
            .stdout("0 [] 1\n0 1\n")
            .get_output()
            .clone();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains("zawk: warning: http_get: "), "{}", stderr);
        assert!(stderr.contains("zawk: warning: http_post: "), "{}", stderr);
    }
}

// An array returned by a builtin can be assigned to a variable inside a function. The discarded
// value of the assignment used to share a type node with the main program's discarded values.
#[test]
fn array_result_assigned_in_function() {
    let prog = r#"
        function g() { r = rparse("ab", "(a)"); return r[1] }
        function h(  r) { r = from_json("{\"a\":1}"); return r["a"] }
        function k(s) { local empty[]; local r[]; r = try from_json(s) else empty; return length(r) }
        BEGIN { x = ""; print g(), h(), k("{\"a\":1}"), k("bad") }"#;
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(*backend_arg)
            .arg(prog)
            .assert()
            .success()
            .stdout("a 1 1 0\n");
    }
}

// Every kind of expression, of every scalar type, compiles when used as a statement.
#[test]
fn expressions_as_statements() {
    let exprs = [
        "1",
        "-1",
        "1.5",
        "\"s\"",
        "i",
        "f",
        "s",
        "-i",
        "!f",
        "!s",
        "i + 1",
        "f * 2.5",
        "s \"t\"",
        "i < f",
        "length(s)",
        "substr(s, 1)",
        "sqrt(f)",
        "int(f)",
        "(i, s) in m",
        "m[s]",
        "i ? f : s",
        "i++",
        "f += 1",
        "s = s \"x\"",
    ];
    for expr in exprs {
        let prog = format!(
            r#"BEGIN {{ i = 2; f = 2.5; s = "a"; m["k"] = 1; {expr}; {expr}
            print "ok" }}"#
        );
        for backend_arg in BACKEND_ARGS {
            Command::cargo_bin("zawk")
                .unwrap()
                .arg(*backend_arg)
                .arg(&prog)
                .assert()
                .success()
                .stdout("ok\n");
        }
    }
}

#[test]
fn single_byte_fs_unterminated_last_record() {
    // With a single-byte FS and an input that does not end in a newline, a program that does not
    // use every field must neither undercount NF on the last record nor yield an extra empty one.
    let cases: &[(&str, &str, &str)] = &[
        ("a,b", "{print $1}", "a\n"),
        ("a,b", "{print NF}", "2\n"),
        ("a,b", "{print $0, NF}", "a,b 2\n"),
        ("x,a,b", "{print $1; n++} END{print n}", "x\n1\n"),
        ("x,a,b", "{print $1, NF}", "x 3\n"),
        ("a,b\nc,d", "{print $1}", "a\nc\n"),
        ("a,b\nc,d", "{print NF}", "2\n2\n"),
        ("a,b\nc,d", "{print NR, NF, $0}", "1 2 a,b\n2 2 c,d\n"),
        ("a,b,", "{print NF}", "3\n"),
        ("a", "{print $1, NF}", "a 1\n"),
    ];
    for backend_arg in BACKEND_ARGS {
        for parallel in [None, Some("-pr")] {
            for (input, prog, expected) in cases {
                let mut cmd = Command::cargo_bin("zawk").unwrap();
                cmd.arg(backend_arg);
                if let Some(p) = parallel {
                    cmd.args([p, "-j2"]);
                }
                cmd.arg("-F,")
                    .arg(prog)
                    .write_stdin(*input)
                    .assert()
                    .success()
                    .stdout(*expected);
            }
        }
    }
}

#[test]
fn csv_tsv_unterminated_single_field_last_record() {
    // A last record without a trailing newline and without any field separator or quote has no
    // offset left in the chunk, but it is not consumed yet and must not be dropped.
    let cases: &[(&str, &[&str], &str, &str)] = &[
        ("x\ny", &["-i", "csv"], "{print NR\": \"$0}", "1: x\n2: y\n"),
        ("x\ny", &["-i", "tsv"], "{print NR\": \"$0}", "1: x\n2: y\n"),
        ("1,2\n3", &["-i", "csv"], "{print $1}", "1\n3\n"),
        ("1\t2\n3", &["-i", "tsv"], "{print $1}", "1\n3\n"),
        ("h\nx", &["-i", "csv", "-H"], "{print $1}", "x\n"),
        ("y", &["-i", "csv"], "{print NR, $0}", "1 y\n"),
        ("x\ny\n", &["-i", "csv"], "{print NR, $0}", "1 x\n2 y\n"),
    ];
    for backend_arg in BACKEND_ARGS {
        for parallel in [None, Some("-pr")] {
            for (input, args, prog, expected) in cases {
                let mut cmd = Command::cargo_bin("zawk").unwrap();
                cmd.arg(backend_arg);
                if let Some(p) = parallel {
                    cmd.args([p, "-j2"]);
                }
                cmd.args(*args)
                    .arg(prog)
                    .write_stdin(*input)
                    .assert()
                    .success()
                    .stdout(*expected);
            }
        }
    }

    // Multiple files and getline.
    let tmpdir = tempdir().unwrap();
    let f1 = tmpdir.path().join("f1");
    let f2 = tmpdir.path().join("f2");
    std::fs::write(&f1, "a\nb").unwrap();
    std::fs::write(&f2, "c\n").unwrap();
    let getline_prog = format!(
        "BEGIN{{while((getline l < \"{}\")>0) print l}}",
        f1.display()
    );
    for backend_arg in BACKEND_ARGS {
        for fmt in ["csv", "tsv"] {
            Command::cargo_bin("zawk")
                .unwrap()
                .args([backend_arg, "-i", fmt, "{print}"])
                .arg(&f1)
                .arg(&f2)
                .assert()
                .success()
                .stdout("a\nb\nc\n");
            Command::cargo_bin("zawk")
                .unwrap()
                .args([backend_arg, "-i", fmt, getline_prog.as_str()])
                .assert()
                .success()
                .stdout("a\nb\n");
        }
    }
}

#[cfg(unix)]
#[test]
fn output_files_beyond_fd_limit() {
    // With more output files than file descriptors, the least recently used files are closed and
    // later reopened for appending, so no output is lost (as in gawk).
    let zawk = assert_cmd::cargo::cargo_bin("zawk");
    for backend_arg in BACKEND_ARGS {
        let tmpdir = tempdir().unwrap();
        let prog = "BEGIN{for(i=0;i<300;i++) print \"a\" i > (\"f\" i)
                         for(i=0;i<300;i++) print \"b\" i > (\"f\" i)
                         close(\"f0\"); print \"c\" > \"f0\"}";
        let out = std::process::Command::new("sh")
            .current_dir(tmpdir.path())
            .arg("-c")
            .arg("ulimit -n 64 && exec \"$0\" \"$@\"")
            .arg(&zawk)
            .args([backend_arg, prog])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(read_to_string(tmpdir.path().join("f0")).unwrap(), "c\n");
        for i in 1..300 {
            let data = read_to_string(tmpdir.path().join(format!("f{i}"))).unwrap();
            assert_eq!(data, format!("a{i}\nb{i}\n"), "file f{i} ({backend_arg})");
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn output_write_error_exit_code() {
    // /dev/full opens fine, but writes to it fail (asynchronously, in the writer thread): the
    // program must not exit successfully.
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .args([backend_arg, "BEGIN{print 1 > \"/dev/full\"}"])
            .assert()
            .code(2);
    }
}

#[cfg(unix)]
#[test]
fn table_and_markdown_broken_pipe_exit_code() {
    // `-o table` and `-o markdown` write the whole output when stdout is closed at exit, and
    // `-o xlsx`/`jsonl`/`parquet`/`avro` finish it then: a reader gone by then still makes zawk
    // exit with 141 (not 0 with a "Broken pipe" message), as the streaming formats do.
    use std::io::Read;
    use std::process::{Command as StdCommand, Stdio};
    let prog = r#"BEGIN { print "a", "b"; for (i = 0; i < 200000; i++) print i, i }"#;
    for fmt in [
        "table", "markdown", "csv", "xlsx", "jsonl", "parquet", "avro",
    ] {
        let mut child = StdCommand::new(assert_cmd::cargo::cargo_bin("zawk"))
            .args(["-o", fmt, prog])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut buf = [0u8; 10];
        child.stdout.as_mut().unwrap().read_exact(&mut buf).unwrap();
        drop(child.stdout.take());
        let output = child.wait_with_output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(141), "{}: {}", fmt, stderr);
        assert_eq!(stderr, "", "{}", fmt);
    }
}

#[test]
fn parquet_avro_invalid_header_flushes_other_outputs() {
    // An invalid `-o avro` header is found by the stdout writer thread: it is reported once and
    // the program exits with 2, but the other outputs (files and `| cmd`) are still flushed,
    // rather than the writer thread exiting the process on its own.
    for (fmt, header, msg) in [("avro", "a:decimal(x)", "invalid avro column type")] {
        for backend_arg in BACKEND_ARGS {
            let dir = tempdir().unwrap();
            let side = dir.path().join("side.txt");
            let cmd_out = dir.path().join("cmd.txt");
            let prog = format!(
                r#"BEGIN {{ for (i = 0; i < 50000; i++) {{ print i > "{}"; print i | "cat > {}" }}
                   print "{}"; for (i = 0; i < 300000; i++) print i }}"#,
                side.display(),
                cmd_out.display(),
                header
            );
            let output = Command::cargo_bin("zawk")
                .unwrap()
                .args([backend_arg, "-o", fmt, &prog])
                .output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(
                output.status.code(),
                Some(2),
                "{fmt} {backend_arg}: {stderr}"
            );
            assert_eq!(
                stderr.matches(msg).count(),
                1,
                "{fmt} {backend_arg}: {stderr}"
            );
            assert_eq!(read_to_string(&side).unwrap().lines().count(), 50000);
            assert_eq!(read_to_string(&cmd_out).unwrap().lines().count(), 50000);
        }
    }
}

#[test]
fn parquet_unknown_type_suffix_is_part_of_name() {
    // `host:port`: a suffix that is not a type is part of the column name, as for `-o avro`,
    // rather than a fatal error caused by the data.
    let dir = tempdir().unwrap();
    let parquet = dir.path().join("hp.parquet");
    for backend_arg in BACKEND_ARGS {
        let out = Command::cargo_bin("zawk")
            .unwrap()
            .args([
                *backend_arg,
                "-o",
                "parquet",
                r#"BEGIN{print "host:port","v:INT64","scheme:path"; print "h:1","2","s:p"}"#,
            ])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{backend_arg}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        std::fs::write(&parquet, out.stdout).unwrap();
        Command::cargo_bin("zawk")
            .unwrap()
            .args(["-i", "parquet", "{print}"])
            .arg(&parquet)
            .assert()
            .success()
            .stdout("{\"host:port\":\"h:1\",\"v\":2,\"scheme:path\":\"s:p\"}\n");
    }
}

#[test]
fn parallel_delete_of_begin_key() {
    // A worker deleting an element BEGIN created: the copies of the other threads must not bring
    // it back when the arrays are merged.
    let dir = tempfile::tempdir().unwrap();
    let mut files = Vec::new();
    for i in 1..=20 {
        let path = dir.path().join(format!("f{:02}", i));
        let mut body = "x\n".repeat(20000);
        if i == 20 {
            body.push_str("TARGET\n");
        }
        std::fs::write(&path, body).unwrap();
        files.push(path);
    }
    let prog = r#"BEGIN { m["k"] = 1; m["j"] = 5 } $0 == "TARGET" { delete m["k"] } { m["j"]++ } END { print ("k" in m) ? "present" : "absent", m["k"] + 0, m["j"] }"#;
    for backend_arg in BACKEND_ARGS {
        for extra in [
            &[][..],
            &["-pf", "-j8"],
            &["-pr", "-j8", "--chunk-size", "4096"],
        ] {
            Command::cargo_bin("zawk")
                .unwrap()
                .arg(backend_arg)
                .args(extra)
                .arg(prog)
                .args(&files)
                .assert()
                .stdout("absent 0 400006\n");
        }
    }
}

#[cfg(unix)]
#[test]
fn stdout_broken_pipe_is_silent() {
    // `zawk ... | head -1`: once the reader of stdout goes away, zawk stops quietly and exits
    // with 141 (128 + SIGPIPE), as the shell reports for gawk killed by SIGPIPE.
    use std::io::{BufRead, BufReader};
    use std::process::{Command as StdCommand, Stdio};
    let prog = "BEGIN { for (i = 0; i < 10000000; i++) print i }";
    for args in [&["-Binterp"][..], &["-Bcranelift"], &["-Bcranelift", "-pr"]] {
        let mut child = StdCommand::new(assert_cmd::cargo::cargo_bin("zawk"))
            .args(args)
            .arg(prog)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        assert_eq!(line, "0\n");
        let output = child.wait_with_output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(141), "{:?}: {}", args, stderr);
        assert_eq!(stderr, "", "{:?}", args);
    }
    // Output to a command that exits early is still an error.
    let output = Command::cargo_bin("zawk")
        .unwrap()
        .arg(r#"BEGIN { for (i = 0; i < 1000000; i++) print i | "head -1" }"#)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("Broken pipe"));
}

#[cfg(unix)]
#[test]
fn stdout_broken_pipe_under_load() {
    // Regression test: when the reader of stdout went away while writes were still pending on the
    // writer thread, tearing down the runtime could panic and drop it a second time (SIGSEGV,
    // SIGBUS or abort instead of 141). The race shows up mostly on a busy machine, so keep the
    // CPUs busy while running `zawk '{print}' file | head -1` repeatedly.
    use std::io::{BufRead, BufReader};
    use std::process::{Command as StdCommand, Stdio};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    let dir = tempdir().unwrap();
    let path = dir.path().join("big.csv");
    {
        let mut f = std::io::BufWriter::new(File::create(&path).unwrap());
        for i in 0..1_000_000 {
            writeln!(f, "{},{},abc,def", i, i * 2).unwrap();
        }
    }
    let stop = Arc::new(AtomicBool::new(false));
    let n_busy = 2 * std::thread::available_parallelism().map_or(4, |n| n.get());
    let busy: Vec<_> = (0..n_busy)
        .map(|_| {
            let stop = stop.clone();
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    std::hint::spin_loop();
                }
            })
        })
        .collect();
    let mut failures = Vec::new();
    for _ in 0..20 {
        let mut child = StdCommand::new(assert_cmd::cargo::cargo_bin("zawk"))
            .arg("{print}")
            .arg(&path)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let output = child.wait_with_output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        if output.status.code() != Some(141) || !stderr.is_empty() {
            failures.push((output.status, stderr));
        }
    }
    stop.store(true, Ordering::Relaxed);
    for t in busy {
        t.join().unwrap();
    }
    assert!(failures.is_empty(), "{:?}", failures);
}

#[test]
fn ignorecase_parallel() {
    // IGNORECASE (set with -v or in BEGIN) applies on the worker threads of -p, to regexes,
    // string comparisons and index().
    let input: String = "ABC x\nabc y\nAbC z\nabd w\n".repeat(500);
    let prog =
        r#"/^abc/ { re++ } $1 == "abc" { eq++ } index($1, "B") { ix++ } END { print re, eq, ix }"#;
    for backend_arg in BACKEND_ARGS {
        for begin in [false, true] {
            let mut cmd = Command::cargo_bin("zawk").unwrap();
            cmd.arg(backend_arg).args(["-pr", "-j4"]);
            let prog = if begin {
                format!("BEGIN {{ IGNORECASE = 1 }} {}", prog)
            } else {
                cmd.args(["-v", "IGNORECASE=1"]);
                prog.to_string()
            };
            cmd.arg(prog)
                .write_stdin(input.clone())
                .assert()
                .success()
                .stdout("1500 1500 2000\n");
        }
    }
}

#[test]
fn parallel_fatal_reported_once() {
    // Every worker of -pr fails on its first record: only the first one prints the error.
    let input: String = (1..=200_000).map(|i| format!("{}\n", i)).collect();
    for _ in 0..5 {
        let out = Command::cargo_bin("zawk")
            .unwrap()
            .args(["-Bcranelift", "-pr", "-j4"])
            .arg(r#"{ re = "(" $1 % 2; if ($0 ~ re) n++ }"#)
            .write_stdin(input.clone())
            .assert()
            .code(2)
            .get_output()
            .stderr
            .clone();
        let stderr = String::from_utf8_lossy(&out);
        assert_eq!(stderr.matches("fatal").count(), 1, "{}", stderr);
    }
}

#[test]
fn parallel_regex_splitter_warns() {
    // Only a record separator of several bytes needs the regex splitter, which reads on one
    // thread: -p must say it runs serially, not stay silent.
    let cases = [
        (
            vec!["-pr", "-v", "RS=;;"],
            "-p r ignored: record separator ';;' needs the regex splitter",
        ),
        (
            vec!["-pf", "-v", "RS=;;"],
            "-p f ignored: record separator ';;' needs the regex splitter",
        ),
    ];
    for (args, warning) in cases {
        let out = Command::cargo_bin("zawk")
            .unwrap()
            .args(args)
            .args(["-F:", "-j4", "{ s += $3 } END { print s }"])
            .write_stdin("a:b:1;;c:d:2;;")
            .assert()
            .success()
            .stdout("3\n")
            .get_output()
            .stderr
            .clone();
        let err = String::from_utf8(out).unwrap();
        assert!(err.contains(warning), "stderr: {err}");
    }
    // A single-byte FS runs in parallel without a warning.
    Command::cargo_bin("zawk")
        .unwrap()
        .args(["-pr", "-j4", "-F:", "{ s += $5 } END { print s }"])
        .write_stdin("a::b::1\nc::d::2\n")
        .assert()
        .success()
        .stdout("3\n")
        .stderr("");
}

#[test]
fn parallel_multi_byte_field_separator() {
    // With a single-byte RS, any FS (several bytes, a regex, blanks with another RS) reads the
    // input in chunks and splits the fields in the workers: -p runs in parallel, silently, and
    // gives the serial result.
    let input: String = (1..=50000)
        .map(|i| format!("k{i}::x{i}, y;{i}\n"))
        .collect();
    let expected_sum = (1..=50000u64).sum::<u64>() * 2;
    let cases: Vec<(Vec<&str>, &str, String)> = vec![
        (
            vec!["-F::"],
            "{ sub(/^k/, \"\", $1); s += $1 } END { print s, NR }",
            format!("{} 50000\n", expected_sum / 2),
        ),
        (
            vec!["-F[,;]"],
            "{ s += $3; n += NF } END { print s, n }",
            format!("{} 150000\n", expected_sum / 2),
        ),
        (
            vec!["-F, "],
            "{ n += NF } END { print n }",
            "100000\n".to_string(),
        ),
        (
            vec!["-F[:;]+"],
            "{ s += $3 + $3 } END { print s }",
            format!("{expected_sum}\n"),
        ),
    ];
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), &input).unwrap();
    for (args, prog, expected) in &cases {
        for mode in [vec![], vec!["-pr", "-j4"]] {
            Command::cargo_bin("zawk")
                .unwrap()
                .args(&mode)
                .args(args)
                .arg(prog)
                .write_stdin(input.clone())
                .assert()
                .success()
                .stdout(expected.clone())
                .stderr("");
        }
        Command::cargo_bin("zawk")
            .unwrap()
            .args(["-pf", "-j4"])
            .args(args)
            .arg(prog)
            .arg(file.path())
            .assert()
            .success()
            .stdout(expected.clone())
            .stderr("");
    }
    // The default FS with an RS other than newline: newlines separate fields too.
    for mode in [vec![], vec!["-pr", "-j4"]] {
        Command::cargo_bin("zawk")
            .unwrap()
            .args(&mode)
            .args(["-v", "RS=;", "{ n += NF } END { print n, NR }"])
            .write_stdin("a b\nc;d\te f;g")
            .assert()
            .success()
            .stdout("7 3\n")
            .stderr("");
    }
    // FS assigned in BEGIN, and a field assignment rebuilding $0 with OFS.
    Command::cargo_bin("zawk")
        .unwrap()
        .args([
            "-pr",
            "-j2",
            "BEGIN { FS = \"::\"; OFS = \"-\" } { $2 = \"X\"; print }",
        ])
        .write_stdin("a::b::c\n")
        .assert()
        .success()
        .stdout("a-X-c\n");
}

#[test]
fn parallel_begin_values_counted_once() {
    // Every worker starts from the values BEGIN set; aggregating them must count those values
    // once, not once per worker, so these programs print the same in serial and parallel mode.
    let input: String = (1..=20000).map(|i| format!("{}\n", i)).collect();
    let cases = [
        (r#"BEGIN { n = 10 } { n++ } END { print n }"#, "20010\n"),
        (
            r#"BEGIN { t = 100 } { t -= 1 } END { print t }"#,
            "-19900\n",
        ),
        (
            r#"BEGIN { f = 0.5 } { f += 1 } END { printf "%.1f\n", f }"#,
            "20000.5\n",
        ),
        (
            r#"BEGIN { n = 10; s = "a" } { x++ } END { print n, s, x }"#,
            "10 a 20000\n",
        ),
        (
            r#"BEGIN { a["x"] = 10; a["y"] = 5 } { a["x"]++ } END { print a["x"], a["y"], length(a) }"#,
            "20010 5 2\n",
        ),
        (
            r#"BEGIN { s = "init" } NR == 5 { s = "set" } END { print s }"#,
            "set\n",
        ),
    ];
    for backend_arg in BACKEND_ARGS {
        for (prog, expected) in cases {
            Command::cargo_bin("zawk")
                .unwrap()
                .arg(backend_arg)
                .args(["-pr", "-j4", "--chunk-size", "1024", prog])
                .write_stdin(input.clone())
                .assert()
                .success()
                .stdout(expected.to_string());
        }
    }
}

#[test]
fn parallel_end_sees_fnr_and_filename_of_last_file() {
    // Several workers may share the last file (`-pr`): END sees the sum of their FNR, and the
    // FNR and FILENAME of the last file, as in serial mode. Threads that get no record of a file
    // (only its end, e.g. the small `c.txt` with `-j4`) must not hide its FILENAME.
    let tmp = tempdir().unwrap();
    let a = tmp.path().join("a.txt");
    let b = tmp.path().join("b.txt");
    let c = tmp.path().join("c.txt");
    let lines = |n: usize| -> String { (1..=n).map(|i| format!("{}\n", i)).collect() };
    std::fs::write(&a, lines(20000)).unwrap();
    std::fs::write(&b, lines(15000)).unwrap();
    std::fs::write(&c, lines(3)).unwrap();
    let prog = r#"END { n = split(FILENAME, p, "/"); print NR, FNR, p[n] }"#;
    let cases: [(&[&std::path::Path], &str); 6] = [
        (&[&a], "20000 20000 a.txt\n"),
        (&[&a, &b], "35000 15000 b.txt\n"),
        (&[&b, &a], "35000 20000 a.txt\n"),
        (&[&a, &a], "40000 20000 a.txt\n"),
        (&[&c], "3 3 c.txt\n"),
        (&[&a, &c], "20003 3 c.txt\n"),
    ];
    for backend_arg in BACKEND_ARGS {
        for mode in ["-pr", "-pf"] {
            for (files, expected) in cases {
                Command::cargo_bin("zawk")
                    .unwrap()
                    .arg(backend_arg)
                    .args([mode, "-j4", "--chunk-size", "1024", prog])
                    .args(files)
                    .assert()
                    .success()
                    .stdout(expected.to_string());
            }
        }
    }
}

#[test]
fn end_sees_filename_of_empty_last_file() {
    // As in gawk: when the last input file is empty, END sees its name in FILENAME and FNR 0,
    // with every reader (whitespace, single-byte FS, CSV, regex RS) and in parallel mode. After
    // `exit`, the input is not read to its end.
    let tmp = tempdir().unwrap();
    std::fs::write(tmp.path().join("one.txt"), "a\n").unwrap();
    std::fs::write(tmp.path().join("two.txt"), "x\ny\n").unwrap();
    std::fs::write(tmp.path().join("empty.txt"), "").unwrap();
    let end = "END { print NR, FNR, FILENAME }";
    let cases: &[(&[&str], &str, &[&str], &str)] = &[
        (&[], end, &["one.txt", "empty.txt"], "1 0 empty.txt\n"),
        (&[], end, &["empty.txt"], "0 0 empty.txt\n"),
        (&[], end, &["empty.txt", "one.txt"], "1 1 one.txt\n"),
        (
            &[],
            end,
            &["one.txt", "empty.txt", "empty.txt"],
            "1 0 empty.txt\n",
        ),
        (&[], end, &["one.txt", "two.txt"], "3 2 two.txt\n"),
        (
            &[],
            "{ print FILENAME, FNR } END { print NR, FNR, FILENAME }",
            &["one.txt", "empty.txt", "two.txt"],
            "one.txt 1\ntwo.txt 1\ntwo.txt 2\n3 2 two.txt\n",
        ),
        (&["-F,"], end, &["one.txt", "empty.txt"], "1 0 empty.txt\n"),
        (
            &["-icsv"],
            end,
            &["one.txt", "empty.txt"],
            "1 0 empty.txt\n",
        ),
        (
            &["-vRS=a+"],
            end,
            &["one.txt", "empty.txt"],
            "2 0 empty.txt\n",
        ),
        // The regex reader used to clear FILENAME (and FNR) at the end of the input.
        (&["-vRS=a+"], end, &["one.txt"], "2 2 one.txt\n"),
        (&["-vRS=a+"], end, &["empty.txt"], "0 0 empty.txt\n"),
        (
            &["-pr", "-j4"],
            end,
            &["one.txt", "empty.txt"],
            "1 0 empty.txt\n",
        ),
        (
            &["-pf", "-j4"],
            end,
            &["two.txt", "empty.txt"],
            "2 0 empty.txt\n",
        ),
        (&["-pr", "-j4"], end, &["empty.txt"], "0 0 empty.txt\n"),
        (
            &[],
            "{ exit } END { print NR, FNR, FILENAME }",
            &["one.txt", "empty.txt"],
            "1 1 one.txt\n",
        ),
        (
            &[],
            "BEGIN { while ((getline l) > 0) n++; print n, FNR, FILENAME }",
            &["one.txt", "empty.txt"],
            "1 0 empty.txt\n",
        ),
    ];
    for backend_arg in BACKEND_ARGS {
        for (opts, prog, files, expected) in cases {
            Command::cargo_bin("zawk")
                .unwrap()
                .current_dir(tmp.path())
                .arg(backend_arg)
                .args(*opts)
                .arg(prog)
                .args(*files)
                .assert()
                .success()
                .stdout(expected.to_string());
        }
    }
}

#[test]
fn parallel_exit_runs_end() {
    // `exit` in BEGIN or the main loop of a parallel program still runs END, and the program exits
    // with the code of `exit` (or of a later `exit code` in END), as in serial mode.
    let input: String = (1..=20000).map(|i| format!("{}\n", i)).collect();
    let cases = [
        (
            r#"$1 == 100 { exit } END { print (NR >= 100), "end" }"#,
            "1 end\n",
            0,
        ),
        (r#"$1 == 100 { exit 3 } END { print "end" }"#, "end\n", 3),
        (
            r#"$1 == 100 { exit 3 } END { print "end"; exit }"#,
            "end\n",
            3,
        ),
        (
            r#"$1 == 100 { exit 3 } END { print "end"; exit 5; print "no" }"#,
            "end\n",
            5,
        ),
        (
            r#"/^5000$/ { found = 1; exit 1 } END { print found }"#,
            "1\n",
            1,
        ),
        (
            r#"function f() { exit 4; print "no" } $1 == 100 { f(); print "no" } END { print "end" }"#,
            "end\n",
            4,
        ),
        (
            r#"function f() { exit 6 } END { print "end"; f(); print "no" }"#,
            "end\n",
            6,
        ),
        (
            r#"BEGIN { exit 2 } { print "no" } END { print "end" }"#,
            "end\n",
            2,
        ),
        (
            r#"BEGIN { exit 2 } { n++; a[$1]; s = s $1 } END { print n+0, length(a), s "|" }"#,
            "0 0 |\n",
            2,
        ),
        (
            r#"BEGIN { x = 1; exit 2 } { n++; m[$1] = $1; t = t $1 } END { print n+0, x, length(m), t "|" }"#,
            "0 1 0 |\n",
            2,
        ),
        (r#"$1 == 100 { exit 7 }"#, "", 7),
    ];
    for backend_arg in BACKEND_ARGS {
        for (prog, expected, rc) in cases {
            for jobs in ["-j1", "-j4"] {
                Command::cargo_bin("zawk")
                    .unwrap()
                    .arg(backend_arg)
                    .args(["-pr", jobs, "--chunk-size", "1024", prog])
                    .write_stdin(input.clone())
                    .assert()
                    .stdout(expected.to_string())
                    .code(rc);
            }
        }
    }
}

#[test]
fn exit_runs_end_with_open_stdin() {
    use std::process::{Command as StdCommand, Stdio};
    use std::time::{Duration, Instant};

    let prog = r#"{ if ($1=="stop") { system("sleep 0.3"); exit 7 } } END { print "done" }"#;
    let input = format!("stop\n{}", "x\n".repeat(1000));
    for backend_arg in BACKEND_ARGS {
        for mode in [&["-p0"][..], &["-pr", "-j2"][..]] {
            let mut child = StdCommand::new(assert_cmd::cargo::cargo_bin("zawk"))
                .arg(backend_arg)
                .args(mode)
                .args(["--chunk-size", "64", prog])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let mut stdin = child.stdin.take().unwrap();
            stdin.write_all(input.as_bytes()).unwrap();
            stdin.flush().unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            let exited = loop {
                if child.try_wait().unwrap().is_some() {
                    break true;
                }
                if Instant::now() >= deadline {
                    break false;
                }
                std::thread::sleep(Duration::from_millis(10));
            };
            drop(stdin);
            if !exited {
                child.kill().unwrap();
            }
            let output = child.wait_with_output().unwrap();
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                exited,
                "{backend_arg} {mode:?}: exit waited for stdin EOF; stderr: {stderr}"
            );
            assert_eq!(output.status.code(), Some(7), "{backend_arg} {mode:?}: {stderr}");
            assert_eq!(output.stdout, b"done\n", "{backend_arg} {mode:?}");
            assert!(output.stderr.is_empty(), "{backend_arg} {mode:?}: {stderr}");
        }
    }
}

#[test]
fn parallel_fatal_error_with_graceful_exit() {
    // One worker calls `exit 0` while the others fail with a fatal error: the fatal workers block
    // until the process exits, so the main thread must exit instead of running END and joining
    // them, which used to hang. Which of the two the main thread sees first depends on thread
    // scheduling, so the exit code may be 0 (`exit 0` wins) or 2 (fatal error wins); what this test
    // guards against is the hang, enforced by the timeout.
    let tmpdir = tempdir().unwrap();
    let files: Vec<String> = (1..=8)
        .map(|i| {
            let p = tmpdir.path().join(format!("f{i}"));
            let mut file = File::create(&p).unwrap();
            for n in 1..=1000 {
                writeln!(file, "{n}").unwrap();
            }
            p.to_str().unwrap().to_string()
        })
        .collect();
    let prog = format!(
        r#"FILENAME == "{}" {{ exit 0 }} FILENAME != "{}" {{ print 1/0 }}"#,
        files[0], files[0]
    );
    for backend_arg in BACKEND_ARGS {
        for _ in 0..5 {
            Command::cargo_bin("zawk")
                .unwrap()
                .arg(backend_arg)
                .args(["-pf", "-j8", &prog])
                .args(&files)
                .timeout(std::time::Duration::from_secs(20))
                .assert()
                .code(vec![0, 2]);
        }
    }
}

#[test]
fn parallel_input_errors() {
    // An input that fails is a fatal error with -pr, as in serial mode: not an early end of input.
    let tmpdir = tempdir().unwrap();
    let path = |name: &str| tmpdir.path().join(name).to_str().unwrap().to_string();
    let missing = path("missing");

    let good = path("good");
    let input: String = (1..=20000).map(|i| format!("{}\n", i)).collect();
    File::create(&good)
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();

    let truncated = path("truncated.gz");
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(input.as_bytes()).unwrap();
    let gz = encoder.finish().unwrap();
    File::create(&truncated)
        .unwrap()
        .write_all(&gz[..gz.len() / 2])
        .unwrap();

    let cases: [(&[&str], &[&str], &str); 4] = [
        (&[], &[&missing], "cannot open file"),
        (&["-icsv"], &[&missing], "cannot open file"),
        (&[], &[&good, &missing], "cannot open file"),
        (&[], &[&truncated], "cannot decompress Gzip file"),
    ];
    for backend_arg in BACKEND_ARGS {
        for (opts, files, msg) in cases {
            for jobs in ["-j2", "-j4"] {
                // No END: the program stops on the error.
                let out = Command::cargo_bin("zawk")
                    .unwrap()
                    .arg(backend_arg)
                    .args(["-pr", jobs, "--chunk-size", "1024"])
                    .args(opts)
                    .arg(r#"{ n++ } END { print "end", n }"#)
                    .args(files)
                    .output()
                    .unwrap();
                let stderr = String::from_utf8_lossy(&out.stderr);
                assert_eq!(out.status.code(), Some(2), "{files:?} {jobs}: {stderr}");
                assert!(stderr.contains(msg), "{files:?} {jobs}: {stderr}");
                assert!(out.stdout.is_empty(), "{files:?} {jobs}: END ran");
            }
        }
    }
}

#[test]
fn lint_before_run() {
    // Errors: the report goes to stderr and the program does not run.
    let out = Command::cargo_bin("zawk")
        .unwrap()
        .args([
            "--lint",
            "BEGIN { print \"ran\"; print substring(\"abc\", 1) }",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    let report = String::from_utf8(out.stderr).unwrap();
    assert!(report.contains("\"E301\""), "{}", report);

    // Warnings only: the report goes to stderr and the program runs.
    let out = Command::cargo_bin("zawk")
        .unwrap()
        .args(["--lint", "BEGIN { print NRR \"ran\" }"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(String::from_utf8(out.stdout).unwrap(), "ran\n");
    assert!(String::from_utf8(out.stderr).unwrap().contains("\"W201\""));

    // --deny-warnings (implies --lint): warnings stop the run with exit code 1.
    let out = Command::cargo_bin("zawk")
        .unwrap()
        .args(["--deny-warnings", "BEGIN { print NRR \"ran\" }"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8(out.stderr).unwrap().contains("\"W201\""));

    // `zawk lint --deny-warnings`: warnings give exit code 1.
    Command::cargo_bin("zawk")
        .unwrap()
        .args(["lint", "BEGIN { print NRR }"])
        .assert()
        .success();
    Command::cargo_bin("zawk")
        .unwrap()
        .args(["lint", "--deny-warnings", "BEGIN { print NRR }"])
        .assert()
        .code(1);
    Command::cargo_bin("zawk")
        .unwrap()
        .args(["--deny-warnings", "BEGIN { print 1 }"])
        .assert()
        .success()
        .stdout("1\n")
        .stderr("");

    // No diagnostics: nothing is printed to stderr; `-v` variables count as set.
    Command::cargo_bin("zawk")
        .unwrap()
        .args(["--lint", "-v", "x=1", "-e", "BEGIN { print x }"])
        .assert()
        .success()
        .stdout("1\n")
        .stderr("");
}

#[test]
fn deny_warnings_counts_operand_assignment_as_set() {
    // `x=1` operands set `x` like `-v x=1`, so `x` is not W201 "used but never set".
    let tmpdir = tempdir().unwrap();
    let data = tmpdir.path().join("d.txt");
    std::fs::write(&data, "a\n").unwrap();
    Command::cargo_bin("zawk")
        .unwrap()
        .args(["--deny-warnings", "{print x}", "x=1"])
        .arg(&data)
        .assert()
        .success()
        .stdout("1\n")
        .stderr("");
    // Other variables are still reported.
    Command::cargo_bin("zawk")
        .unwrap()
        .args(["--deny-warnings", "{print y}", "x=1"])
        .arg(&data)
        .assert()
        .code(1);
    // `zawk lint` too.
    let out = Command::cargo_bin("zawk")
        .unwrap()
        .args(["lint", "{print x}", "x=1"])
        .arg(&data)
        .output()
        .unwrap();
    assert!(
        !String::from_utf8(out.stdout).unwrap().contains("W201"),
        "W201 for operand-assigned variable"
    );
}

#[test]
fn lint_skips_leading_operand_assignment() {
    // `OFS=,` before the input file is an assignment, not a file to sample.
    let tmpdir = tempdir().unwrap();
    let csv = tmpdir.path().join("f.csv");
    std::fs::write(&csv, "a,b\n1,2\n").unwrap();
    let out = Command::cargo_bin("zawk")
        .unwrap()
        .args(["lint", "{print $1,$2}", "OFS=,"])
        .arg(&csv)
        .output()
        .unwrap();
    let report = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{report}");
    assert!(!report.contains("E002"), "{report}");
}

#[test]
fn inspect_files() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let inspect = |args: &[&str]| {
        let out = Command::cargo_bin("zawk")
            .unwrap()
            .arg("inspect")
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    let csv = dir.join("demo.csv");
    let report = inspect(&[csv.to_str().unwrap()]);
    assert!(
        report.contains("Format:  csv (read with: zawk -i csv -H"),
        "{}",
        report
    );
    assert!(report.contains("│ $3    │ age  │ INT64  │"), "{}", report);
    assert!(report.contains("│ age         │ INT64       │ 8      │ 49    │             5 │ 27.8 │ 19.8796 │  10 │  24 │  48 │     5 │           0.00% │"), "{}", report);

    let jsonl = dir.join("demo.jsonl");
    let report = inspect(&["-o", "md", "-n", "2", jsonl.to_str().unwrap()]);
    assert!(report.contains("## Sample (first 2 rows)\n\n| id | name | age |\n| ---: | --- | ---: |\n| 1 | Jackie | 48 |\n"), "{}", report);

    let parquet = dir.join("types.parquet");
    let report = inspect(&["-o", "markdown", parquet.to_str().unwrap()]);
    assert!(
        report.contains("| $8 | amount | DECIMAL(10,2) |"),
        "{}",
        report
    );
    assert!(
        report.contains("| active | BOOLEAN | 0 | 1 | 2 |"),
        "{}",
        report
    );
}

#[test]
fn llm_prompt() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let llm = |args: &[&str]| {
        let out = Command::cargo_bin("zawk")
            .unwrap()
            .current_dir(&dir)
            .arg("llm")
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    // CSV with -H: the run and lint command lines, the raw lines, the schema and the summary,
    // the function reference, and the question last.
    let prompt = llm(&["-i", "csv", "-H", "demo.csv", "how many adults?"]);
    assert!(
        prompt.contains("```sh\nzawk -i csv -H '<PROGRAM>' demo.csv\n```"),
        "{}",
        prompt
    );
    assert!(
        prompt.contains("```sh\nzawk lint -i csv -H '<PROGRAM>' demo.csv\n```"),
        "{}",
        prompt
    );
    assert!(
        prompt.contains("- Header: `-H`: the first line is the header"),
        "{}",
        prompt
    );
    assert!(
        prompt.contains("```text\nid,name,age\n1,Jackie,48\n"),
        "{}",
        prompt
    );
    assert!(prompt.contains("| $3 | age | INT64 |"), "{}", prompt);
    assert!(
        prompt.contains("| age | INT64 | 8 | 49 | 5 | 27.8 |"),
        "{}",
        prompt
    );
    assert!(
        prompt.contains("## Text\nlength([x: any]) -> int\n"),
        "{}",
        prompt
    );
    assert!(
        prompt.ends_with("# Question\n\nhow many adults?\n"),
        "{}",
        prompt
    );

    // Parquet: the rows as awk sees them, as there are no text lines.
    let prompt = llm(&["-i", "parquet", "demo.parquet", "average age"]);
    assert!(
        prompt.contains("- Header: implied by `-i parquet`"),
        "{}",
        prompt
    );
    assert!(
        prompt.contains("First 5 rows, as awk sees the fields:\n\n| id | name | age |"),
        "{}",
        prompt
    );
    assert!(!prompt.contains("raw text of the file"), "{}", prompt);

    // Text: the field separator and the number of fields; no summary.
    let prompt = llm(&["-F", ",", "-o", "jsonl", "-n", "2", "demo.csv", "names"]);
    assert!(
        prompt.contains("zawk -F , -o jsonl '<PROGRAM>' demo.csv"),
        "{}",
        prompt
    );
    assert!(
        prompt.contains("```text\nid,name,age\n1,Jackie,48\n```"),
        "{}",
        prompt
    );
    assert!(
        prompt.contains("Fields per line (NF) with this FS in these lines: 3."),
        "{}",
        prompt
    );
    assert!(prompt.contains("- Output format: `-o jsonl`"), "{}", prompt);
    assert!(!prompt.contains("Summary of the columns"), "{}", prompt);

    // Without a question (the last argument is an input file): no Question section.
    let prompt = llm(&["-i", "csv", "-H", "demo.csv"]);
    assert!(
        prompt.contains("```sh\nzawk -i csv -H '<PROGRAM>' demo.csv\n```"),
        "{}",
        prompt
    );
    assert!(!prompt.contains("# Question"), "{}", prompt);
    assert!(prompt.contains("answers the user's question"), "{}", prompt);
    assert!(
        prompt.ends_with("in at most three sentences.\n"),
        "{}",
        prompt
    );

    // A given question is not empty, and the input files must be readable.
    Command::cargo_bin("zawk")
        .unwrap()
        .args(["llm", "demo.csv", " "])
        .assert()
        .code(2);
    Command::cargo_bin("zawk")
        .unwrap()
        .args(["llm", "missing.csv", "q"])
        .assert()
        .code(2);
}

#[test]
fn nullish_coalescing() {
    // `??` takes the right side when the left one is uninitialized, empty or zero, and binds
    // tighter than concatenation; the left side is evaluated once.
    let prog = r#"function f() { calls++; return "v" }
BEGIN {
    print name ?? "Guest"
    name = ""; print "Hello " name ?? "Guest"
    name = 0; print name ?? "Guest"
    name = "Bob"; print "Hello " name ?? "Guest"
    print x ?? y ?? "z"
    print 1 + n ?? 41
    print f() ?? "w", calls
    print "0" ?? "a", "0.0" ?? "b", "+0" ?? "c", " -0 " ?? "d", "0x0" ?? "e", 0.5 ?? "f"
}
{ print $1 ?? "none", $2 ?? "none", $3 ?? "none" }"#;
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(*backend_arg)
            .arg(prog)
            .write_stdin("0 abc\n")
            .assert()
            .stdout(
                "Guest\nHello Guest\nGuest\nHello Bob\nz\n42\nv 1\na b c d e 0.5\nnone abc none\n",
            );
    }
}

#[test]
fn nullish_coalescing_operands() {
    // The right operand may have a sign, `!` or `++`; the left one may be a postfix increment;
    // `??` binds tighter than unary minus and `^`; an array element on the left is not created.
    let prog = r#"function f(arr) { return arr["k"] ?? "def" }
BEGIN {
    print i++ ?? "z", i
    print u ?? x++, x
    print u ?? -1, u ?? !y, u ?? ++k, k
    a[1]; print a[2] ?? "missing", length(a)
    a[3] = 0; print a[3] ?? "zero", length(a)
    a[4] = "v"; print a[4] ?? "d"
    print -u ?? 5, 1 + u ?? 5, u ?? 2 ^ 2
    print f(m), length(m); m["k"] = "hi"; print f(m)
    print m["a", "b"] ?? "multi", length(m)
}"#;
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(*backend_arg)
            .arg(prog)
            .assert()
            .stdout("z 1\n0 1\n-1 1 1 1\nmissing 1\nzero 2\nv\n-5 6 4\ndef 0\nhi\nmulti 1\n");
    }
}

#[test]
fn nullish_assign() {
    // `l ??= r` assigns `r` only when `l` is uninitialized, empty or zero; `r` is not evaluated
    // otherwise, and an array element's subscript is evaluated once.
    let prog = r#"function f() { calls++; return "w" }
BEGIN { x ??= 5; x ??= 7; y = "0.0"; y ??= "d"; print x, y, (z ??= 3) + 1, z
    i = 1; a[i++] ??= "v"; a[1] ??= f(); a[i++] ??= f(); print i, a[1], a[2], length(a), calls
    n ??= m ??= 4; print n, m
    k = 1; b[k] ??= (k = 2); for (x in b) print x, b[x], k }
{ OFS ??= ","; total[$1] ??= 10; total[$1] += $2; $3 ??= "c"; print }
END { print total["a"], total["b"] }"#;
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(*backend_arg)
            .arg(prog)
            .write_stdin("a 1\nb 2\na 3\n")
            .assert()
            .stdout("5 d 4 3\n3 v w 2 1\n4 4\n1 2 2\na 1 c\nb 2 c\na 3 c\n14 12\n");
    }
}

#[test]
fn try_else() {
    // `try E else F` clears ERRNO and evaluates E: the result is E if ERRNO is still empty (and
    // ERRNO gets back its previous value), F otherwise, which reads ERRNO. Stdlib warnings are
    // not printed inside E; F extends to the end of an assignment and may follow a newline.
    let prog = r#"function fail() { return digest("NOPE", "x") }
function ok() { return 42 }
function noret(s) { x = s }
function handler(e) { print "handled: " e; return -1 }
BEGIN {
    ERRNO = "outer"
    a = try ok() else "fb"; print a, ERRNO
    b = try fail() else "fb"; print b, ERRNO
    n = try fail() else handler(ERRNO); print n
    try noret(1) else handler(ERRNO); print x
    c = try fail() else 10 + 1; print c
    print "a" (try fail() else "B"), try ok() + 1 else 0
    y = try fail() else
        "nl"; print y
    if (1) z = try fail() else "zz"; else z = "no"
    print z
    for (i = try ok() else 0; i < 43; i++) print "i=" i
}"#;
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(*backend_arg)
            .arg(prog)
            .assert()
            .stdout(
                "42 outer\nfb digest: unsupported algorithm \"NOPE\"\nhandled: digest: unsupported algorithm \"NOPE\"\n-1\n\
                 1\n11\naB 43\nnl\nzz\ni=42\n",
            )
            .stderr("");
    }
}

#[test]
fn try_else_without_value() {
    // an `E` with no value gives `F` when it fails, and an uninitialized value when it succeeds
    let prog = r#"
function noret() { }
function send() { publish("Notification", "hello") }
BEGIN {
    x = try publish("Notification", "hello") else "c2"; print "[" x "]"
    n = try send() else 5; print n + 1
    v = try noret() else "unused"; print "[" v "]"
}"#;
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .args([*backend_arg, prog])
            .assert()
            .success()
            .stdout("[c2]\n6\n[]\n");
        // an array `F` is the result when `E` fails
        Command::cargo_bin("zawk")
            .unwrap()
            .args([
                *backend_arg,
                r#"BEGIN { d["a"] = 1; r = try publish("Notification", "x") else d; print length(r), r["a"] }"#,
            ])
            .assert()
            .success()
            .stdout("1 1\n");
    }
}

#[test]
fn try_else_late_array_inference() {
    // a scalar `F` must not reach the result before the array type of `E` is known
    let prog = r#"
function g1(s) { return g2(s) }
function g2(s) { return g3(s) }
function g3(s) { return chars(s) }
function rec(n) { if (n > 0) return rec(n - 1); return chars("ab") }
function ignore(a) { return chars("abcd") }
function viaglobal() { return G }
function caller(s) { y = try g3(s) else ""; return y }
BEGIN {
    G[1] = 2
    a = try g1("abc") else ""; print length(a)
    b = try rec(3) else "x"; print length(b)
    c = try ignore(unset) else ""; print length(c)
    e = try viaglobal() else ""; print length(e)
    f = caller("abcde"); print length(f)
}"#;
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .args([*backend_arg, prog])
            .assert()
            .success()
            .stdout("3\n2\n4\n1\n5\n");
    }
}

#[test]
fn try_else_handled_failures() {
    // A failure that an inner `try` handled (in the same expression, or in a function the outer
    // `E` calls) does not make the outer `try` fail; one in an inner `F` does.
    let prog = r#"function fail() { return digest("NOPE", "x") }
function safe() { return try fail() else "default" }
BEGIN {
    ERRNO = "old"
    v = try safe() else "outer"; print v, ERRNO
    w = try (try fail() else "b") else "c"; print w, ERRNO
    u = try (try fail() else fail()) else "c"; print u
}"#;
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(*backend_arg)
            .arg(prog)
            .assert()
            .stdout("default old\nb old\nc\n")
            .stderr("");
    }
}

#[test]
fn try_else_exit_in_e() {
    // `exit` inside `E` leaves the `try`: failures in END are reported again.
    let prog = r#"function bye() { exit 0 }
BEGIN { x = try bye() else 1 }
END { y = digest("NOPE", "x"); print "END ERRNO=" ERRNO }"#;
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(*backend_arg)
            .arg(prog)
            .assert()
            .stdout("END ERRNO=digest: unsupported algorithm \"NOPE\"\n")
            .stderr("zawk: warning: digest: unsupported algorithm \"NOPE\"\n");
    }
}

#[test]
fn try_else_array_results() {
    // `E` may return an array: a scalar `F` then gives a new empty array (F is still evaluated),
    // an array `F` is the result.
    let prog = r#"function fail(m) { print m; return 0 }
function g(s) { local empty[]; return try from_json(s) else empty }
BEGIN {
    rows = try sqlite_query("tests/demo.sqlite3", "select 1 as a") else ""; print length(rows), rows[1]
    rows = try sqlite_query("tests/demo.sqlite3", "select * from nope") else fail("query failed: " ERRNO)
    print length(rows)
    r = try from_json("[1,2]") else ""; print length(r), r[2]
    for (i = 0; i < 3; i++) { s = try from_json(i == 1 ? "[" : "[7]") else ""; s["k"] = 1; print i, length(s) }
    d["x"] = 5; t = try from_json("{") else d; print length(t), t["x"]
    t = try from_json("{") else NONE; t["k"] = 1; print length(t), length(NONE)
    print length(g("{")), length(g("[1,2,3]"))
}"#;
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(*backend_arg)
            .arg(prog)
            .assert()
            .stdout(
                "1 1\nquery failed: sqlite_query: no such table: nope\n0\n2 2\n0 2\n1 1\n2 2\n1 5\n1 0\n0 3\n",
            )
            .stderr("");
    }
    // A scalar `E` with an array `F` is still an error.
    Command::cargo_bin("zawk")
        .unwrap()
        .arg(r#"BEGIN { x = try json_value("{", "$.a") else d; d[1] = 1 }"#)
        .assert()
        .failure();
}

#[test]
fn try_else_errors() {
    // `try` needs `else`, and is a keyword.
    for prog in ["BEGIN { x = try f() }", "BEGIN { try += 1 }"] {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(prog)
            .assert()
            .failure();
    }
    // `++`/`--` and a regex starting with `=` can still start the expression of `try`.
    Command::cargo_bin("zawk")
        .unwrap()
        .arg("BEGIN { i = 1; print try ++i else 0; print try --i else 0; print try /=/ ? 1 : 0 else 2 }")
        .assert()
        .success()
        .stdout("2\n1\n0\n");
    for (args, msg) in [
        (&["BEGIN { try = 1 }"][..], "`try` is a keyword"),
        (&["BEGIN { try /= 2 }"], "`try` is a keyword"),
        (&["BEGIN { try++ }"], "`try` is a keyword"),
        (&["BEGIN { try[1] = 1 }"], "`try` is a keyword"),
        (&["function f(try) { } BEGIN { }"], "`try` is a keyword"),
        (&["BEGIN { print try }"], "`try` is a keyword"),
        (&["BEGIN { f(try, 1) }"], "`try` is a keyword"),
        (&["-v", "try=1", "BEGIN { }"], "reserved word"),
        (&["BEGIN { }", "try=1"], "reserved word"),
    ] {
        let out = Command::cargo_bin("zawk")
            .unwrap()
            .args(args)
            .assert()
            .failure()
            .get_output()
            .stderr
            .clone();
        let err = String::from_utf8(out).unwrap();
        assert!(err.contains(msg), "{:?}: {}", args, err);
    }
}

#[test]
fn hex_strings_are_numbers_everywhere() {
    // One string-to-number conversion: arithmetic, comparisons, truth values, printf and sorting
    // all read `0x` prefixed input (with an optional sign) as hexadecimal; there are no `0o`/`0b`
    // prefixes.
    let prog = r#"{
    print $1+0, -$1, int($1), $2+0, ($1==16), ($1>15), ($2<0), ($3==0)
    printf "%d %x %.1f %c\n", $1, $4, $2, $5
    print ($6 ? "t" : "f"), "0x8000000000000000"+0, "0x-5"+0, $7+0, float("0b101"), float("0o17")
    a[1] = $1; a[2] = "9"; a[3] = $4; n = asort(a); print a[1], a[2], a[3]
}"#;
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(*backend_arg)
            .arg(prog)
            .write_stdin("0x10 -0x10 0x0 0x1A 0x41 0X0 0b101\n")
            .assert()
            .stdout("16 -16 16 -16 1 1 1 1\n16 1a -16.0 A\nf 9223372036854775808 0 0 0 0\n9 0x10 0x1A\n");
    }
}

#[test]
fn default_fs_blanks_are_the_same_everywhere() {
    // With the default FS, `\r` separates fields (so a CRLF line ending is not part of the last
    // field) whether the record is main input, read by getline, assigned to $0 or split().
    let dir = tempdir().unwrap();
    let crlf = dir.path().join("crlf.txt");
    std::fs::write(&crlf, "a b\r\n").unwrap();
    let f = crlf.to_str().unwrap().replace('\\', "\\\\");
    let prog = format!(
        r#"BEGIN {{
    getline < "{f}"; print NF, length($2)
    "cat {f}" | getline; print NF, length($2)
}}
{{
    print NF, length($2)
    n = split($0, p); print n, length(p[2])
    $0 = $0; print NF, length($2)
    n = split(" \tx\r\ny  ", q, " ", s); print n, q[1] q[2], length(s[0]), length(s[1]), length(s[2])
    n = split("a::b:", r, ":"); print n, r[1] r[3], length(r[4]), split("", r, ":")
}}"#
    );
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(*backend_arg)
            .arg(&prog)
            .arg(&crlf)
            .assert()
            .stdout("2 1\n2 1\n2 1\n2 1\n2 1\n2 xy 2 2 2\n4 ab 0 0\n");
    }
}

#[test]
fn stdlib_bad_arguments_do_not_panic() {
    // Arguments that used to panic (or abort on a huge allocation) inside stdlib functions.
    let cases = [
        (
            r#"BEGIN { print length(sprintf("%.*f", 70000, 1)) }"#,
            "70002\n",
        ),
        (
            r#"BEGIN { print length(parse("a b", "{x} {y")), length(parse("", "{")) }"#,
            "0 0\n",
        ),
        (
            r#"BEGIN { m = variant("("); print "[" m["name"] "][" m["value"] "]" }"#,
            "[][]\n",
        ),
        (
            r#"BEGIN { m = variant(" week(5) "); print m["name"], m["value"] }"#,
            "week 5\n",
        ),
        (r#"BEGIN { print length(hex2rgb("\xff\xfe")) }"#, "0\n"),
    ];
    for backend_arg in BACKEND_ARGS {
        for (prog, expected) in cases {
            Command::cargo_bin("zawk")
                .unwrap()
                .arg(backend_arg)
                .arg(prog)
                .assert()
                .success()
                .stdout(expected.to_string());
        }
        let out = Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .arg("BEGIN { print mkpass(1e19) }")
            .assert()
            .code(2)
            .get_output()
            .clone();
        assert!(String::from_utf8_lossy(&out.stderr).contains("mkpass: length"));
    }
}

#[test]
fn char_at_out_of_range_is_empty() {
    let prog = r#"BEGIN { print "[" char_at("abc", 0) "]" char_at("abc", 1) "[" char_at("abc", -1) "]" char_at("abc", 3) "[" char_at("abc", 4) "]" }"#;
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .args([*backend_arg, prog])
            .assert()
            .success()
            .stdout("[]a[]c[]\n");
    }
}

#[test]
fn index_with_regex_literal_is_error() {
    // `index(s, /re/)` used to search for "0" or "1" (the value of `$0 ~ /re/`) and return 0.
    for prog in [
        r#"BEGIN { print index("abc", /b/) }"#,
        r#"BEGIN { print last_index("abc", /b/) }"#,
    ] {
        for backend_arg in BACKEND_ARGS {
            let out = Command::cargo_bin("zawk")
                .unwrap()
                .args([*backend_arg, prog])
                .assert()
                .failure()
                .stdout("")
                .get_output()
                .clone();
            assert!(
                String::from_utf8_lossy(&out.stderr)
                    .contains("regexp constant as second argument is not allowed")
            );
        }
    }
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .args([
                *backend_arg,
                r#"BEGIN { print index("abc", "b"), match("abc", /b/) }"#,
            ])
            .assert()
            .success()
            .stdout("2 2\n");
    }
}

#[test]
fn float_literals_with_trailing_dot() {
    let prog = r#"BEGIN { print 1., 0., 3.e1, -1., 1.E+2, .5, 1.+1 }"#;
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .args([*backend_arg, prog])
            .assert()
            .success()
            .stdout("1 0 30 -1 100 0.5 2\n");
    }
}

#[test]
fn uninitialized_values_are_strnums() {
    // Missing elements and unassigned variables compare as 0 with numbers and as "" with strings,
    // whatever the type of the array or variable; copies keep that, other strings do not.
    let cases = [
        (
            r#"BEGIN { a["j"] = "s"; print (a["k"] == 0), (a["k"] == ""), (a["k"] < "a") }"#,
            "1 1 1\n",
        ),
        (
            r#"BEGIN { n = split("", arr); print (arr[1] == 0) }"#,
            "1\n",
        ),
        (
            r#"BEGIN { if (0) x = "a"; y = x; print (x == 0), (y == 0), (("" x) == 0) }"#,
            "1 1 0\n",
        ),
        (
            r#"BEGIN { getline x < "/dev/null"; print (x == 0) }"#,
            "1\n",
        ),
        (
            r#"BEGIN { x = "10"; a["j"] = "10"; print (x < 9), (a["j"] < 9) }"#,
            "1 1\n",
        ),
        (
            r#"BEGIN { a[1] = 5; b = a[2]; c = b; print "[" b "]" "[" c "]", (b == 0) }"#,
            "[][] 1\n",
        ),
        (
            r#"BEGIN { a[1] = 5; for (i = 1; i <= 2; i++) { b = a[i]; print "[" b "]" } }"#,
            "[5]\n[]\n",
        ),
        (
            r#"function f(n) { if (n) return n * 2 } BEGIN { x = f(0); print "[" f(3) "]" "[" f(0) "]" "[" x "]" }"#,
            "[6][][]\n",
        ),
        (
            r#"function f(n) { if (n > 0) { f(n - 1); return } return n } BEGIN { print "[" f(2) "]" "[" f(0) "]" }"#,
            "[][0]\n",
        ),
    ];
    for (prog, expected) in cases {
        for backend_arg in BACKEND_ARGS {
            Command::cargo_bin("zawk")
                .unwrap()
                .args([*backend_arg, prog])
                .assert()
                .success()
                .stdout(expected);
        }
    }
}

#[test]
fn data_function_results_are_strnums() {
    // Results of functions that read external data compare numerically when they look like
    // numbers, as fields and `split` results do; numbers with more digits must not compare as
    // strings ("100" < "30").
    let cases = [
        (r#"BEGIN { m = from_json("{\"age\":100}"); print (m["age"] > 30) }"#, "1\n"),
        (r#"BEGIN { m = json_flatten("{\"a\":{\"b\":100}}"); print (m["a.b"] > 30) }"#, "1\n"),
        (r#"BEGIN { print (json_value("{\"age\":100}", "$.age") > 30) }"#, "1\n"),
        (r#"BEGIN { print (json_get("{\"age\":100}", "age") > 30) }"#, "1\n"),
        (r#"BEGIN { m = json_query("[100, 5]", "$[*]"); print (m[1] > 30), (m[2] > 30) }"#, "1 0\n"),
        (r#"BEGIN { m = from_csv("100,abc"); print (m[1] > 30), (m[2] > 30) }"#, "1 1\n"),
        (r#"BEGIN { m = pairs("a=100,b=x"); print (m["a"] > 30) }"#, "1\n"),
        (r#"BEGIN { m = url("http://h:8080/p"); print (m["port"] > 900) }"#, "1\n"),
        (r#"BEGIN { m = parse("age 100", "age {n}"); print (m["n"] > 30) }"#, "1\n"),
        (r#"BEGIN { m = rparse("age 100", "age (\\d+)"); print (m[1] > 30) }"#, "1\n"),
        (r#"BEGIN { print (getenv("ZAWK_TEST_NUM") > 30) }"#, "1\n"),
        (r#"BEGIN { print (xml_value("<r><a>100</a></r>", "/r/a") > 30) }"#, "1\n"),
        (r#"BEGIN { m = xml_query("<r><a>100</a></r>", "//a"); print (m[1] > 30) }"#, "1\n"),
        (r#"BEGIN { print (html_value("<p>100</p>", "p") > 30) }"#, "1\n"),
        (r#"BEGIN { m = html_query("<p>100</p>", "p"); print (m[1] > 30) }"#, "1\n"),
        (r#"BEGIN { m = system2("echo 100"); print (m["stdout"] > 30) }"#, "1\n"),
        (
            r#"BEGIN { m = sqlite_query("tests/demo.sqlite3", "select 100 as n"); print (m[1] > 30) }"#,
            "1\n",
        ),
        // Non-numeric results still compare as strings.
        (r#"BEGIN { print (json_get("{\"n\":\"abc\"}", "n") > 30) }"#, "1\n"),
    ];
    for (prog, expected) in cases {
        for backend_arg in BACKEND_ARGS {
            Command::cargo_bin("zawk")
                .unwrap()
                .env("ZAWK_TEST_NUM", "100")
                .args([*backend_arg, prog])
                .assert()
                .success()
                .stdout(expected);
        }
    }
}

// HTTP response bodies and status codes are external text too: they compare numerically when
// they look like numbers ("100" > 30, "200" > 30, unlike string comparison).
#[test]
fn http_response_values_are_strnums() {
    use std::io::Read;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let _ = stream.read(&mut [0u8; 65536]);
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\n100");
        }
    });
    let prog = format!(
        r#"BEGIN {{
        r = http_get("{url}"); print (r["text"] > 30), (r["status"] > 30)
        p = http_post("{url}", "x"); print (p["text"] > 30), (p["status"] > 30)
    }}"#
    );
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(*backend_arg)
            .arg(&prog)
            .assert()
            .success()
            .stdout("1 1\n1 1\n");
    }
}

#[test]
fn to_json_keeps_empty_values_and_sorts_keys() {
    let prog = r#"BEGIN { a["k"] = "v"; a["e"] = ""; print to_json(a); for (i = 2; i >= 0; i--) b["k" i] = i; print to_json(b) }"#;
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .args([*backend_arg, prog])
            .assert()
            .success()
            .stdout("{\"e\":\"\",\"k\":\"v\"}\n{\"k0\":0,\"k1\":1,\"k2\":2}\n");
    }
}

#[test]
fn to_json_infers_numbers_in_string_arrays() {
    let prog = r#"BEGIN {
        a["x"] = 1; a["y"] = 2.5; print to_json(a)
        b["x"] = 1; b["y"] = "s"; b["zero"] = "007"; b["plus"] = "+1"; b["hex"] = "0x10"
        b["bool"] = "true"; b["overflow"] = "1e999"; print to_json(b)
        c[1] = "5"; c[2] = "007"; c[3] = "+1"; c[4] = "0x10"; print to_json(c)
    }
    { d["a"] = $1; d["b"] = $2; print to_json(d) }"#;
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .args([*backend_arg, prog])
            .write_stdin("5 007\n")
            .assert()
            .success()
            .stdout(concat!(
                "{\"x\":1,\"y\":2.5}\n",
                "{\"bool\":\"true\",\"hex\":\"0x10\",\"overflow\":\"1e999\",\"plus\":\"+1\",\"x\":1,\"y\":\"s\",\"zero\":\"007\"}\n",
                "[5,\"007\",\"+1\",\"0x10\"]\n",
                "{\"a\":5,\"b\":\"007\"}\n",
            ));
    }
}

#[test]
fn to_json_non_finite_floats_are_null() {
    let prog = r#"BEGIN { x = 1e308 * 10; a["k"] = x; print to_json(x), to_json(-x), to_json(log(-1)), to_json(1.5), to_json(a) }"#;
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .args([*backend_arg, prog])
            .assert()
            .success()
            .stdout("null null null 1.5 {\"k\":null}\n");
    }
}

#[test]
fn to_json_float_arrays_match_scalar_floats() {
    let prog = r#"BEGIN {
        x = 1e308 * 10; n = log(-1)
        a["x"] = 1.0; a["y"] = 2.5; a["inf"] = x; a["nan"] = n; print to_json(a), to_json(1.0)
        b[1] = 1.0; b[2] = -x; b[3] = n; b[4] = 0.5; print to_json(b)
        c[1] = 3.0; c[3] = x; print to_json(c)
    }"#;
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .args([*backend_arg, prog])
            .assert()
            .success()
            .stdout(concat!(
                "{\"inf\":null,\"nan\":null,\"x\":1,\"y\":2.5} 1\n",
                "[1,null,null,0.5]\n",
                "{\"1\":3,\"3\":null}\n",
            ));
    }
}

#[test]
fn json_values_are_decoded() {
    let prog = r#"BEGIN {
        x = from_json("[1,null,\"s\"]"); print "[" x[2] "]", length(x[2])
        o = from_json("{\"n\":null}"); print ("n" in o), length(o["n"])
        print json_value("{\"a\":\"line1\\nline2 \\\"q\\\"\"}", "$.a")
        print "[" json_value("{\"a\":null}", "$.a") "]", json_value("{\"a\":[1,2]}", "$.a")
        q = json_query("{\"b\":[{\"n\":\"x\\ty\"},{\"n\":2}]}", "$.b[*].n"); print q[1] "|" q[2]
    }"#;
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .args([*backend_arg, prog])
            .assert()
            .success()
            .stdout("[] 0\n1 0\nline1\nline2 \"q\"\n[] [1,2]\nx\ty|2\n");
    }
}

#[test]
fn json_object_functions() {
    let prog = r#"BEGIN {
        s = "{\"name\":\"Jack\",\"age\":18,\"n\":null}"
        print json_has(s, "name"), json_has(s, "n"), json_has(s, "x"), json_has("[1]", "0"), json_has("bad", "a")
        print json_get(s, "name") "|" json_get(s, "age") "|" json_get(s, "n") "|" json_get(s, "x") "|"
        print json_set(s, "age", 20)
        print json_set(s, "city", "Beijing"), json_set("", "a", "[1]"), json_set("bad", "a", 1)
        print json_del(s, "name"), json_del(s, "x")
    }"#;
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .args([*backend_arg, prog])
            .assert()
            .success()
            .stdout(concat!(
                "1 1 0 0 0\n",
                "Jack|18|||\n",
                "{\"name\":\"Jack\",\"age\":20,\"n\":null}\n",
                "{\"name\":\"Jack\",\"age\":18,\"n\":null,\"city\":\"Beijing\"} {\"a\":[1]} bad\n",
                "{\"age\":18,\"n\":null} {\"name\":\"Jack\",\"age\":18,\"n\":null}\n",
            ));
    }
}

#[test]
fn json_functions_invalid_json() {
    // invalid JSON is a failure (ERRNO, caught by `try`), told apart from a missing value; empty
    // text is no document, and `json_set`/`json_del` also fail on valid JSON that is not an object
    let prog = r#"BEGIN {
        n = split("json_value json_query json_has json_get json_set json_del", names, " ")
        bad = "<html>Bad Gateway</html>"
        for (i = 1; i <= n; i++) {
            f = names[i]
            ERRNO = ""
            if (f == "json_value") r = json_value(bad, "$.a")
            else if (f == "json_query") r = length(json_query(bad, "$.a"))
            else if (f == "json_has") r = json_has(bad, "a")
            else if (f == "json_get") r = json_get(bad, "a")
            else if (f == "json_set") r = json_set(bad, "a", 1)
            else r = json_del(bad, "a")
            print f, r, (ERRNO ~ ("^" f ": invalid JSON \"<html>Bad Gateway</html>\": ")) ? "errno" : "[" ERRNO "]"
        }
        ERRNO = ""
        print json_value("", "$.a") "|" json_get("", "a") "|" json_has(" ", "a") "|" json_set("", "a", 1) "|" json_del("", "a") "|" ERRNO
        print json_value("{\"a\":1}", "$.b") "|" json_get("{\"a\":1}", "b") "|" json_has("[1]", "0") "|" ERRNO
        print json_set("[1,2]", "a", 1), ERRNO
        print json_del("3", "a"), ERRNO
        print try json_value(bad, "$.id") else "fallback"
        print try json_value("{\"id\":7}", "$.id") else "fallback"
    }"#;
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .args([*backend_arg, prog])
            .assert()
            .success()
            .stdout(concat!(
                "json_value  errno\n",
                "json_query 0 errno\n",
                "json_has 0 errno\n",
                "json_get  errno\n",
                "json_set <html>Bad Gateway</html> errno\n",
                "json_del <html>Bad Gateway</html> errno\n",
                "||0|{\"a\":1}||\n",
                "||0|\n",
                "[1,2] json_set: not a JSON object: \"[1,2]\"\n",
                "3 json_del: not a JSON object: \"3\"\n",
                "fallback\n",
                "7\n",
            ));
    }
}

#[test]
fn publish_unknown_scheme() {
    // a URL publish cannot send to is a failure (ERRNO, caught by `try`), never a desktop notification
    let prog = r#"BEGIN {
        ERRNO = ""; publish("redis://u:secret@127.0.0.1:6379/x", "hello"); print ERRNO
        ERRNO = ""; publish("nats//typo", "hello"); print ERRNO
        print try publish("Notification", "hello") else "caught"
    }"#;
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .args([*backend_arg, prog])
            .assert()
            .success()
            .stdout(concat!(
                "publish: unsupported scheme \"redis\", expected nats://, nats+tls://, kafka://, mqtt://, mqtts:// or desktop://\n",
                "publish: invalid URL \"nats//typo\", expected nats://, nats+tls://, kafka://, mqtt://, mqtts:// or desktop://\n",
                "caught\n",
            ));
    }
}

#[test]
fn for_in_order_is_reproducible() {
    let prog = r#"{ a[$1]; b[NR] = $1 } END { for (k in a) printf "%s", k; for (k in b) printf " %s", k; print "" }"#;
    let input = "x\ny\nz\nw\nv\nfoo\nbar\nbaz\n";
    let run = |backend_arg: &str| {
        let out = Command::cargo_bin("zawk")
            .unwrap()
            .args([backend_arg, prog])
            .write_stdin(input)
            .output()
            .unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap()
    };
    let expected = run(BACKEND_ARGS[0]);
    for backend_arg in BACKEND_ARGS {
        for _ in 0..5 {
            assert_eq!(run(backend_arg), expected, "backend {}", backend_arg);
        }
    }
}

#[test]
fn tsv_escapes_round_trip() {
    // `-o tsv` escapes backslashes, tabs, newlines and carriage returns, and `-i tsv` reverses
    // them, so a literal `\n` survives a round trip.
    let prog = r#"BEGIN { print "lit\\n", "tab\there", "nl\nx", "cr\ry", "bs\\" }"#;
    let escaped = "lit\\\\n\ttab\\there\tnl\\nx\tcr\\ry\tbs\\\\\n";
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(String::from(*backend_arg))
            .args(["-o", "tsv", prog])
            .assert()
            .success()
            .stdout(escaped);
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(String::from(*backend_arg))
            .args([
                "-i",
                "tsv",
                r#"{ for (i = 1; i <= NF; i++) printf "[%s]", $i; print "" }"#,
            ])
            .write_stdin(String::from(escaped) + "x\\\\\\\\y\tq\\\ttail\n")
            .assert()
            .success()
            .stdout("[lit\\n][tab\there][nl\nx][cr\ry][bs\\]\n[x\\\\y][q\\][tail]\n");
    }
}

#[test]
fn tsv_unknown_escape_keeps_raw_bytes() {
    // An unknown escape keeps the backslash and the next byte as is, even a non-UTF-8 byte.
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(String::from(*backend_arg))
            .args(["-i", "tsv", r#"{ printf "[%s][%s]\n", $1, $2 }"#])
            .write_stdin(&b"a\\q\tb\\\xe9c\n"[..])
            .assert()
            .success()
            .stdout(&b"[a\\q][b\\\xe9c]\n"[..]);
    }
}

#[test]
fn csv_tsv_field_assignment() {
    // Assigning fields, NF or $0 (including through sub/gsub) works for CSV and TSV input:
    // fields keep the new value and $0 is rebuilt with OFS.
    let cases: &[(&str, &str, &str, &str)] = &[
        (
            "csv",
            r#"{ sub(/a/, "X"); print; gsub(/b/, "Y", $2); print $2; print }"#,
            "a,b\n",
            "X,b\nY\nX Y\n",
        ),
        (
            "tsv",
            r#"{ $2 = "Y"; print $1, $2; print }"#,
            "a\tb\n",
            "a Y\na Y\n",
        ),
        ("csv", r#"{ $2 = "Y"; print }"#, "a,b,c\n", "a Y c\n"),
        (
            "csv",
            r#"BEGIN { OFS = "," } { NF = 2; print; $5 = "e"; print NF, $0 }"#,
            "a,b,c\n",
            "a,b\n5,a,b,,,e\n",
        ),
        (
            "csv",
            r#"{ $0 = "x,\"y,z\",w"; print NF, $2 }"#,
            "a\n",
            "3 y,z\n",
        ),
        (
            "tsv",
            r#"{ $0 = "p\\tq\tr"; print NF, $1 }"#,
            "a\n",
            "2 p\tq\n",
        ),
        (
            "csv",
            r#"{ gsub(/"/, "", $2); print $2 }"#,
            "a,\"b\"\"c\",d\n",
            "bc\n",
        ),
    ];
    for backend_arg in BACKEND_ARGS {
        for (ifmt, prog, input, expected) in cases {
            Command::cargo_bin("zawk")
                .unwrap()
                .arg(String::from(*backend_arg))
                .args(["-i", ifmt, prog])
                .write_stdin(*input)
                .assert()
                .success()
                .stdout(*expected);
        }
    }
}

#[test]
fn unbraced_pattern_terminated_by_semicolon() {
    // POSIX allows `;` as a rule terminator, so `pattern ;` is a complete rule.
    let cases = [
        (r#"NR==1; END{print "e"}"#, "a\ne\n"),
        ("/a/;/b/", "a\nb\n"),
        ("/a/ ; /b/", "a\nb\n"),
        ("1;1", "a\na\nb\nb\n"),
        (r#"NR==1,NR==2; END{print "e"}"#, "a\nb\ne\n"),
        ("NR==1;\nNR==2", "a\nb\n"),
        (r#"NR==2;{print "x"}"#, "x\nb\nx\n"),
    ];
    for backend_arg in BACKEND_ARGS {
        for (prog, expected) in cases {
            Command::cargo_bin("zawk")
                .unwrap()
                .arg(String::from(*backend_arg))
                .arg(prog)
                .write_stdin("a\nb\n")
                .assert()
                .success()
                .stdout(expected);
        }
    }
}

#[test]
fn asort_asorti_how() {
    // The optional third argument of asort/asorti is one of the predefined
    // `PROCINFO["sorted_in"]` orders.
    let prog = r#"BEGIN {
    a["x"] = 10; a["y"] = 9; a["z"] = 100
    n = asort(a, b, "@val_num_desc"); print n, b[1], b[2], b[3]
    asort(a, b, "@val_str_asc"); print b[1], b[2], b[3]
    asort(a, b, "@ind_str_desc"); print b[1], b[2], b[3]
    asort(a, b); print b[1], b[2], b[3]
    asorti(a, k, "@val_num_desc"); print k[1], k[2], k[3]
    asort(a, a, "@val_num_asc"); print a[1], a[2], a[3]
}"#;
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(*backend_arg)
            .arg(prog)
            .assert()
            .stdout("3 100 10 9\n10 100 9\n100 9 10\n9 10 100\nz x y\n9 10 100\n");
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(*backend_arg)
            .arg(r#"BEGIN { a[1] = 1; asort(a, b, "cmp") }"#)
            .assert()
            .failure();
    }
}

#[test]
fn folded_regex_constants_in_sub_and_split() {
    // At -O3, constant patterns of sub/gsub/gensub/split/patsplit are compiled ahead of time;
    // split()'s special separators ("", " ", single characters) and IGNORECASE are not folded.
    let prog = r#"{
        s = $0; n = sub(/a+/, "<&>", s); t = $0; m = gsub(/[[:alpha:]]+/, "[&]", t)
        g = gensub(/(b)(c)/, "\\2\\1", "g")
        k = split($0, A, /[ ,]+/); k2 = split($0, B, ","); k3 = split($0, C, " "); k4 = split($0, D, "")
        p = patsplit($0, P, /[a-z]+/, S); q = split($0, Q, /,/, QS)
        print s, n, t, m, g, k, A[k], k2, k3, k4, p, P[1], S[p], q, QS[1]
    }"#;
    let input = "aab bc,déé éé, x\nbcbc,cc  z\n\n";
    let expected = "<aa>b bc,déé éé, x 1 [aab] [bc],[déé] [éé], [x] 5 aab cb,déé éé, x 5 x 3 4 16 4 aab  3 ,\n\
                    bcbc,cc  z 0 [bcbc],[cc]  [z] 3 cbcb,cc  z 3 z 2 2 10 3 bcbc  2 ,\n \
                    0  0  0  0 0 0 0   0 \n";
    for backend_arg in BACKEND_ARGS {
        for opt in ["-O0", "-O3"] {
            Command::cargo_bin("zawk")
                .unwrap()
                .args([*backend_arg, opt, prog])
                .write_stdin(input)
                .assert()
                .success()
                .stdout(expected);
        }
        Command::cargo_bin("zawk")
            .unwrap()
            .args([
                *backend_arg,
                "-O3",
                r#"BEGIN { IGNORECASE = 1 } { gsub(/a/, "x"); print $0, split("1A2a3", P, /a/) }"#,
            ])
            .write_stdin("AaA\n")
            .assert()
            .success()
            .stdout("xxx 3\n");
    }
}

#[test]
fn user_input_in_commands() {
    // As in gawk, input may be used in commands run by pipes and system().
    let prog =
        r#"{ cmd = "echo " $1; cmd | getline x; print x; system("echo " $2); print $1 | "cat" }"#;
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .arg(prog)
            .write_stdin("a b\n")
            .assert()
            .success()
            .stdout("a\nb\na\n");
    }
}

#[test]
fn local_variables() {
    let cases: &[(&str, &str)] = &[
        // A local is only visible in its rule, and shadows a global of the same name.
        (
            r#"{ a = "g" } { local a = "jackie"; print a } { print "[" a "]" }"#,
            "jackie\n[g]\njackie\n[g]\n",
        ),
        (r#"{ local a = "jackie" } { print "[" a "]" }"#, "[]\n[]\n"),
        // A local is uninitialized on each run of its rule.
        ("{ local n; n++; print n }", "1\n1\n"),
        (r#"{ local n; print "[" n "]"; n++ }"#, "[]\n[]\n"),
        ("{ local arr[]; arr[NR] = 1; print length(arr) }", "1\n1\n"),
        (
            r#"{ if (NR == 2) { local x = "set" } print "[" x "]" }"#,
            "[]\n[set]\n",
        ),
        (
            "{ for (i = 0; i < 3; i++) { local n; n++; printf \"%d \", n } print \"\" }",
            "1 1 1 \n1 1 1 \n",
        ),
        // The scope starts after the declaration, and its initializer reads the outer variable.
        (
            "BEGIN { a = 10 } { print a; local a = a + 1; print a } END { print a }",
            "10\n11\n10\n11\n10\n",
        ),
        (
            "{ local a = 1, b = a + 1, m[]; m[1]; print a, b, length(m) }",
            "1 2 1\n1 2 1\n",
        ),
        // Locals of a function are new on each call, and are not globals.
        (
            "function f(n) { local acc[]; local s = 0; for (i = 1; i <= n; i++) { acc[i] = i; s += i } return s \":\" length(acc) } { print f(NR) }",
            "1:1\n3:2\n",
        ),
        (
            "function fact(n) { local r = 1; if (n > 1) r = n * fact(n - 1); return r } { print fact(NR + 3) }",
            "24\n120\n",
        ),
        (
            r#"function g() { return x } { local x = 7; print "[" g() "]" }"#,
            "[]\n[]\n",
        ),
        (r#"{ local x = NR; print f"x={x}" }"#, "x=1\nx=2\n"),
        // Extra arguments do not land in the slots of the callee's locals, but are evaluated.
        (
            r#"function f(a) { local x, y = 1; print "x=[" x "]", y } { f(1, 2, 3) }"#,
            "x=[] 1\nx=[] 1\n",
        ),
        (
            r#"function f(a) { local tmp[]; tmp["k"] = 1; return length(tmp) } { data["x"]; data["y"]; print f(1, data), length(data) }"#,
            "1 2\n1 2\n",
        ),
        (
            "function f(a) { local x; return a x } { n = 0; print f(1, n++), n }",
            "1 1\n1 1\n",
        ),
    ];
    for (prog, expected) in cases {
        for backend_arg in BACKEND_ARGS {
            Command::cargo_bin("zawk")
                .unwrap()
                .arg(backend_arg)
                .arg(prog)
                .write_stdin("a\nb\n")
                .assert()
                .stdout(expected.to_string());
        }
    }
    let out = Command::cargo_bin("zawk")
        .unwrap()
        .arg("{ local NR = 1 }")
        .write_stdin("")
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("cannot declare the special variable `NR' as local"),
        "{}",
        stderr
    );
    let errors = [
        (
            "BEGIN { local SUBSEP = \"x\" }",
            "cannot declare the special variable `SUBSEP' as local",
        ),
        (
            "function f() { return 1 } BEGIN { local f = 2 }",
            "function `f' cannot be declared as a local variable",
        ),
        (
            "BEGIN { local f = 2 } function f() { return 1 }",
            "function `f' cannot be declared as a local variable",
        ),
        (
            "BEGIN { local x = 1, x = 2 }",
            "local variable `x' is declared twice in the same statement",
        ),
        (
            "BEGIN { local x; x[1] = 1; print length(x) }",
            "line 1, column 18: attempt to use scalar `x` as an array (declare it with `local x[]`)",
        ),
        (
            "BEGIN { local y; y = 1; local x; x[1] = 1 }",
            "line 1, column 34: attempt to use scalar `x` as an array",
        ),
    ];
    for (prog, expected) in errors {
        let out = Command::cargo_bin("zawk")
            .unwrap()
            .arg(prog)
            .write_stdin("")
            .output()
            .unwrap();
        assert!(!out.status.success(), "{}", prog);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains(expected), "{}: {}", prog, stderr);
    }
}

#[test]
fn match_expression() {
    let input = "x info 20ms\nx 3.0 1500ms\nx Eek 5ms\nx danger W\nx zzz -\n";
    let cases: &[(&str, &str)] = &[
        // Strings, numbers (compared as numbers with a strnum subject), regexes and alternatives.
        (
            r#"{ local level = match $2 {
"info"             => 1,
"warn"             => 2,
3                  => 3,
/^E/               => 3,
"fatal" | "danger" => 4,

_                  => 0
}
print level }"#,
            "1\n3\n3\n4\n0\n",
        ),
        // `/re/ as m` binds the groups of the match in the value of the arm.
        (
            r#"{ print match $3 { /^W/ => "warn", /(\d+)ms/ as m => m[1] > 1000 ? "slow" : "ok", _ => "info" } }"#,
            "ok\nslow\nok\nwarn\ninfo\n",
        ),
        // Without `_`, no match is "". Arms may be separated by newlines.
        (
            "{ print \"[\" match $2 {\n  \"info\" => \"I\"\n  /^E/ => \"E\"\n} \"]\" }",
            "[I]\n[]\n[E]\n[]\n[]\n",
        ),
        // The subject is evaluated once; a parenthesized subject is not a call of match().
        (
            "{ n = 0; r = match (++n) { 2 => \"a\", 1 => \"b\" }; print r, n }",
            "b 1\nb 1\nb 1\nb 1\nb 1\n",
        ),
        (
            "NR == 1 { print match $2 { _ => \"d\" }, match $2 {} \"|\" }",
            "d |\n",
        ),
        // `m` is local to its arm, and match() is still the builtin.
        (
            r#"NR == 1 { m = "keep"; print match $0 { /(i)nfo/ as m => m[1] }, m, match($0, /info/) }"#,
            "i keep 3\n",
        ),
        // Nested matches, and a match in a pattern and in a recursive function.
        (
            "NR <= 2 { print match $2 { \"info\" => match NR { 1 => \"one\" }, _ => \"other\" } }",
            "one\nother\n",
        ),
        ("match $2 { /^[0-9]/ => 1 } { print $2 }", "3.0\n"),
        (
            r#"function f(s) { return match s { /^d(.*)/ as g => g[1], "" => "-", _ => f(substr(s, 2)) } } NR == 4 { print f("xxdz"), f("xx") }"#,
            "z -\n",
        ),
    ];
    for (prog, expected) in cases {
        for backend_arg in BACKEND_ARGS {
            Command::cargo_bin("zawk")
                .unwrap()
                .arg(backend_arg)
                .arg(prog)
                .write_stdin(input)
                .assert()
                .stdout(expected.to_string());
        }
    }
    let errors = [
        (
            "BEGIN { print match 1 { _ => 1, 2 => 3 } }",
            "`_' must be the last arm of a match expression",
        ),
        (
            "BEGIN { print match 1 { x => 1 } }",
            "a match pattern is a number, a string, a regex or `_', got `x'",
        ),
        (
            "BEGIN { print match 1 { /a/ ass m => 1 } }",
            "expected `as` after the regex of a match arm, got `ass'",
        ),
        (
            "BEGIN { print match 1 { /a/ as NR => 1 } }",
            "cannot bind the special variable `NR' in a match arm",
        ),
    ];
    for (prog, expected) in errors {
        let out = Command::cargo_bin("zawk")
            .unwrap()
            .arg(prog)
            .write_stdin("")
            .output()
            .unwrap();
        assert!(!out.status.success(), "{}", prog);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains(expected), "{}: {}", prog, stderr);
    }
}

#[test]
fn sqlite_positional_params() {
    // values with quotes or SQL in them are bound as data, not spliced into the statement
    let input = "1,O'Brien\n2,x'); drop table u; --\n";
    let prog = r#"BEGIN { sqlite_execute(DB, "create table u(id int, name text)") }
{ p[1] = $1; p[2] = $2; n += sqlite_execute(DB, "insert into u values(?, ?)", p) }
END {
    print n
    q[1] = "O'Brien"; print sqlite_query(DB, "select id, typeof(id) from u where name = ?", q)[1]
    rows = sqlite_query(DB, "select name from u order by id")
    for (i = 1; i <= length(rows); i++) print rows[i]
    print sqlite_execute(DB, "delete from u")
}"#;
    for backend_arg in BACKEND_ARGS {
        let tmpdir = tempdir().unwrap();
        let db = tmpdir.path().join("params.db");
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(*backend_arg)
            .arg("-F,")
            .arg("-v")
            .arg(format!("DB={}", db.display()))
            .arg(prog)
            .write_stdin(input)
            .assert()
            .stdout("2\n1,integer\nO'Brien\nx'); drop table u; --\n2\n");
    }
}

#[test]
fn udf_array_params_shared_instance() {
    // several call sites passing untyped variables to the same function must all become maps
    let cases: &[(&str, &str)] = &[
        (
            r#"function add(arr, k) { arr[k]++ } { add(cnt, $1); add(tot, $2) } END { print length(cnt), length(tot) }"#,
            "2 3\n",
        ),
        (
            r#"function f(x) { x["k"] = 1 } BEGIN { f(y); f(z); print length(y), length(z) }"#,
            "1 1\n",
        ),
        (
            r#"function inner(a) { a["k"] = 1 } function outer(b) { inner(b) } BEGIN { outer(p); outer(q); print length(p), length(q) }"#,
            "1 1\n",
        ),
        (
            r#"function f(x) { x["k"] = 1 } function g(  a, b) { f(a); f(b); print length(a), length(b) } BEGIN { g() }"#,
            "1 1\n",
        ),
    ];
    for (prog, out) in cases {
        for backend_arg in BACKEND_ARGS {
            Command::cargo_bin("zawk")
                .unwrap()
                .arg(String::from(*backend_arg))
                .arg(String::from(*prog))
                .write_stdin("a 1\nb 2\na 3\n")
                .assert()
                .success()
                .stdout(String::from(*out));
        }
    }
}

// `-O -1` runs the bytecode interpreter, so it cannot be combined with `-B cranelift`.
#[test]
fn opt_level_minus_one_forces_interp() {
    for args in [&["-O", "-1"][..], &["-O", "-1", "-B", "interp"][..]] {
        Command::cargo_bin("zawk")
            .unwrap()
            .args(args)
            .arg("BEGIN{for(i=0;i<10;i++) s+=i; print s}")
            .assert()
            .success()
            .stdout("45\n");
    }
    let out = Command::cargo_bin("zawk")
        .unwrap()
        .args(["-O", "-1", "-B", "cranelift", "BEGIN{print 1}"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("conflicts with `-B cranelift`"));
}

// Structured output (`-o ...`) ignores a user-set OFS/ORS: CSV/TSV escaping and the
// jsonl/markdown/table/parquet writers depend on the format's own separators.
#[test]
fn output_format_ignores_ofs_ors() {
    let cases: &[(&[&str], &str, &str)] = &[
        (
            &["-o", "csv"],
            r#"BEGIN{OFS=";"; ORS="|"; print "a;b","c,d"}"#,
            "a;b,\"c,d\"\n",
        ),
        (&["-o", "tsv"], r#"BEGIN{OFS=","; print "a","b"}"#, "a\tb\n"),
        (
            &["-o", "jsonl"],
            r#"BEGIN{OFS=","; print "a","b"; print 1,2}"#,
            "{\"a\":\"1\",\"b\":\"2\"}\n",
        ),
        (
            &["-v", "OFS=,", "-o", "jsonl"],
            r#"BEGIN{print "a","b"; print 1,2}"#,
            "{\"a\":\"1\",\"b\":\"2\"}\n",
        ),
    ];
    for backend_arg in BACKEND_ARGS {
        for (args, prog, out) in cases {
            Command::cargo_bin("zawk")
                .unwrap()
                .arg(String::from(*backend_arg))
                .args(*args)
                .arg(*prog)
                .assert()
                .success()
                .stdout(String::from(*out));
        }
    }
}

// Under TSV-based output (`-o tsv/jsonl/markdown/table/...`) the writers unescape `\\`, `\t`,
// `\n` and `\N`. `printf` text keeps its tabs/newlines as the row structure, but its backslashes
// are escaped, so a literal backslash is not unescaped a second time.
#[test]
fn printf_backslashes_under_tsv_output() {
    let cases: &[(&[&str], &str, &str)] = &[
        (
            &["-o", "jsonl"],
            r#"BEGIN{print "h1","h2"; printf "%s\t%s\n", "p\\n", "q"}"#,
            "{\"h1\":\"p\\\\n\",\"h2\":\"q\"}\n",
        ),
        (
            &["-o", "jsonl"],
            r#"BEGIN{print "h"; printf "%s\n", "\\N"}"#,
            "{\"h\":\"\\\\N\"}\n",
        ),
        (
            &["-o", "jsonl"],
            r#"BEGIN{print "h"; printf "a"; printf "b\n"}"#,
            "{\"h\":\"ab\"}\n",
        ),
        (&["-o", "tsv"], r#"BEGIN{printf "%s\t%d\n", "a\\b", 3}"#, "a\\\\b\t3\n"),
        // CSV output leaves printf text as is.
        (&["-o", "csv"], r#"BEGIN{printf "%s,%d\n", "a\\b", 3}"#, "a\\b,3\n"),
    ];
    for backend_arg in BACKEND_ARGS {
        for (args, prog, out) in cases {
            Command::cargo_bin("zawk")
                .unwrap()
                .arg(String::from(*backend_arg))
                .args(*args)
                .arg(*prog)
                .assert()
                .success()
                .stdout(String::from(*out));
        }
    }
}

// Under TSV-based output only stdout is escaped: `print`/`printf` to stderr, a file or a command
// write plain text (no TSV escaping, OFS as set).
#[test]
fn tsv_output_does_not_escape_redirected_print() {
    let cases: &[(&[&str], &str, &str, &str)] = &[
        (
            &["-o", "tsv"],
            r#"{ printf "%s\n", $1 > "/dev/stderr"; print $1, $2 > "/dev/stderr"; print $1 }"#,
            "a\\\\b\n",
            "a\\b\na\\b\tc\n",
        ),
        (
            &["-o", "jsonl"],
            r#"BEGIN{OFS="|"} { print "h"; print $1, $2 | "cat 1>&2"; printf "%s\n", $1 }"#,
            "{\"h\":\"a\\\\b\"}\n",
            "a\\b|c\n",
        ),
        // `> "/dev/stdout"` is stdout
        (&["-o", "tsv"], r#"{ printf "%s\n", $1 > "/dev/stdout" }"#, "a\\\\b\n", ""),
    ];
    for backend_arg in BACKEND_ARGS {
        for (args, prog, out, err) in cases {
            Command::cargo_bin("zawk")
                .unwrap()
                .arg(String::from(*backend_arg))
                .args(*args)
                .arg(*prog)
                .write_stdin("a\\b c\n")
                .assert()
                .success()
                .stdout(String::from(*out))
                .stderr(String::from(*err));
        }
    }
}

// `-o jsonl` accepts the Parquet/Avro type suffixes: numeric types are numbers, `bool` a boolean,
// and the other types strings; an unknown suffix stays part of the name.
#[test]
fn jsonl_accepts_parquet_avro_type_suffixes() {
    Command::cargo_bin("zawk")
        .unwrap()
        .args([
            "-o",
            "jsonl",
            r#"BEGIN{print "a:int","b:float","c:bool","d:date","e:decimal(10,2)","f:port";
                    print 1, 2.5, "true", "2024-01-02", "3.14", 80}"#,
        ])
        .assert()
        .success()
        .stdout(
            "{\"a\":1,\"b\":2.5,\"c\":true,\"d\":\"2024-01-02\",\"e\":3.14,\"f:port\":\"80\"}\n",
        );
}

#[test]
fn jsonl_explicit_numeric_columns_preserve_input_precision() {
    let input = concat!(
        "9007199254740993.0\n",
        "-9007199254740993.0\n",
        "9007199254740991.0\n",
        "9007199254740992.0\n",
        "9.007199254740993e15\n",
        "-9.007199254740993E+15\n",
        "90071992547409930e-1\n",
        "-90071992547409930e-1\n",
        "9223372036854775807.0\n",
        "-9223372036854775808.0\n",
        "18446744073709551615.0\n",
        "0.123456789012345678901234567890\n",
    );
    let expected: String = input.lines().map(|v| format!("{{\"v\":{v}}}\n")).collect();
    for backend_arg in BACKEND_ARGS {
        for suffix in ["int64", "float64", "decimal(20,2)", "auto"] {
            Command::cargo_bin("zawk")
                .unwrap()
                .args([*backend_arg, "-p0", "-i", "csv", "-o", "jsonl"])
                .arg(format!("BEGIN {{print \"v:{suffix}\"}} {{print $1}}"))
                .write_stdin(input)
                .assert()
                .success()
                .stdout(expected.clone())
                .stderr("");
        }
    }
}

#[test]
fn jsonl_explicit_numeric_columns_warn_on_invalid_values() {
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .args([*backend_arg, "-p0", "-i", "csv", "-o", "jsonl"])
            .arg("BEGIN {print \"v:int64\"} {print $1}")
            .write_stdin("1e999\nabc\n")
            .assert()
            .success()
            .stdout("{\"v\":null}\n{\"v\":null}\n")
            .stderr("zawk: jsonl column \"v\" (Number): 2 invalid value(s) written as null\n");
    }
}

#[test]
fn invalid_constant_regex_in_unreachable_code() {
    let cases: &[(&str, &str)] = &[
        (
            r#"BEGIN{print "x"; if (0) { print "(a" ~ "(a" } else print "fine"}"#,
            "x\nfine\n",
        ),
        (
            r#"function f(){ return "(a" ~ "(a" } BEGIN{print "x"; if (ARGC > 5) print f(); print "ok"}"#,
            "x\nok\n",
        ),
        (
            r#"BEGIN{s="x"; if (0) { sub("(a", "b", s); gsub("[", "b", s) } print s}"#,
            "x\n",
        ),
    ];
    for backend_arg in BACKEND_ARGS {
        for (prog, out) in cases {
            Command::cargo_bin("zawk")
                .unwrap()
                .arg(String::from(*backend_arg))
                .arg(*prog)
                .assert()
                .success()
                .stdout(String::from(*out));
        }
        // Still a fatal error once the pattern is actually used.
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(String::from(*backend_arg))
            .arg(r#"BEGIN{print "x"; print "(a" ~ "(a"}"#)
            .assert()
            .failure()
            .stdout("x\n");
    }
}

#[test]
fn mktime_dst_gap_and_overlap() {
    // 02:30 does not exist on 2024-03-10 in New York: use EST (the offset before the jump), as
    // C's mktime; 01:30 on 2024-11-03 occurs twice: the earlier (EDT) instant
    let prog = r#"BEGIN {
        print mktime("2024 3 10 2 30 0"), mktime("2024 3 10 1 30 0"), mktime("2024 3 10 3 30 0")
        print mktime("2024 11 3 1 30 0")
    }"#;
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .env("TZ", "America/New_York")
            .arg(backend_arg)
            .arg(prog)
            .assert()
            .success()
            .stdout("1710055800 1710052200 1710055800\n1730611800\n");
    }
}

#[test]
fn date_add_date_text() {
    // date text is parsed as mktime does, a numeric string is a timestamp, a float keeps its value
    let prog = r#"BEGIN {
        print strftime("%F %T", date_add("2024-01-31 10:00:00", 1, "month")), strftime("%F", date_add("2024-01-01", 1, "day"))
        print date_add("1704067200", 1, "day"), date_add(1704067200.7, 1, "day")
        print date_add("not a date", 1, "day"), ERRNO
    }"#;
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .env("TZ", "UTC")
            .arg(backend_arg)
            .arg(prog)
            .assert()
            .success()
            .stdout("2024-02-29 10:00:00 2024-01-02\n1704153600 1704153600\n-1 date_add: invalid date time \"not a date\"\n");
    }
}

#[test]
fn date_diff_trunc_iso8601_date_text() {
    // as date_add: date text is parsed as mktime does, a numeric string (a field) is a timestamp
    let prog = r#"BEGIN {
        print date_diff("day", "2024-01-01", "2024-03-01"), date_diff("day", mktime("2024-01-01"), "2024-01-08"), date_diff("s", "1704067200", 1704067260)
        print strftime("%F %T", date_trunc("month", "2024-02-15 10:30:00")), date_trunc("day", "1704070800")
        print to_iso8601("2024-01-01"), to_iso8601("2024-02-15 10:37:42 +08:00"), to_iso8601("0")
        print to_iso8601(0.1234), to_iso8601(1.9), to_iso8601("1.9")
        print date_diff("day", "bad", "2024-01-01"), ERRNO
        print date_trunc("day", "bad"), ERRNO
        print "[" to_iso8601("bad") "]", ERRNO
    }"#;
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .env("TZ", "UTC")
            .arg(backend_arg)
            .arg(prog)
            .assert()
            .success()
            .stdout(concat!(
                "60 7 60\n",
                "2024-02-01 00:00:00 1704067200\n",
                "2024-01-01T00:00:00.000Z 2024-02-15T02:37:42.000Z 1970-01-01T00:00:00.000Z\n",
                "1970-01-01T00:00:00.000Z 1970-01-01T00:00:01.000Z 1970-01-01T00:00:01.000Z\n",
                "0 date_diff: invalid date time \"bad\"\n",
                "-1 date_trunc: invalid date time \"bad\"\n",
                "[] to_iso8601: invalid date time \"bad\"\n",
            ));
    }
}

#[test]
fn date_add_and_date_diff() {
    // month ends are clamped; a day across the DST spring forward is 23 hours, 24 hours is not a
    // day; only complete months and years count
    let prog = r#"BEGIN {
        t = mktime("2024-01-31 10:00:00")
        print strftime("%F %T", date_add(t, 1, "month")), strftime("%F", date_add(t, 1, "y")), strftime("%F", date_add(t, -1, "quarter"))
        s = mktime("2024-03-09 12:00:00"); print date_add(s, 1, "day") - s, date_add(s, 24, "hours") - s
        print date_diff("day", mktime("2024-01-01"), mktime("2024-03-01")), date_diff("month", t, mktime("2024-02-29")), date_diff("month", mktime("2024-03-31"), mktime("2024-02-28"))
        print date_diff("year", mktime("2024-02-29"), mktime("2025-02-28")), date_diff("month", mktime("2024-02-29"), mktime("2024-01-31")), date_diff("week", mktime("2024-01-15"), mktime("2024-01-01")), date_diff("h", t, t + 7199)
        print date_add(t, 1, "fortnight"), date_diff("x", 1, 2), ERRNO
    }"#;
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .env("TZ", "America/New_York")
            .arg(backend_arg)
            .arg(prog)
            .assert()
            .success()
            .stdout("2024-02-29 10:00:00 2025-01-31 2023-10-31\n82800 86400\n60 0 -1\n0 0 -2 1\n-1 0 date_diff: invalid unit \"x\"\n");
    }
}

#[test]
fn date_trunc_units() {
    // weeks start on Monday; the second 01:30 of the DST fall back keeps its own offset
    let prog = r#"BEGIN {
        t = mktime("2024-02-15 10:37:42")
        print strftime("%F %T", date_trunc("minute", t)), strftime("%T", date_trunc("h", t)), strftime("%F %T", date_trunc("day", t))
        print strftime("%F %a", date_trunc("week", t)), strftime("%F", date_trunc("month", t)), strftime("%F", date_trunc("quarter", mktime("2024-08-20"))), strftime("%F", date_trunc("year", t))
        f = mktime("2024 11 03 01 30 00"); print date_trunc("hour", f + 3600) - f, date_trunc("day", f + 3600) == mktime("2024-11-03"), date_trunc("s", t) == t
        print date_trunc("fortnight", t), ERRNO
    }"#;
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .env("TZ", "America/New_York")
            .arg(backend_arg)
            .arg(prog)
            .assert()
            .success()
            .stdout("2024-02-15 10:37:00 10:00:00 2024-02-15 00:00:00\n2024-02-12 Mon 2024-02-01 2024-07-01 2024-01-01\n1800 1 1\n-1 date_trunc: invalid unit \"fortnight\"\n");
    }
}

#[test]
fn markdown_program() {
    let tmpdir = tempdir().unwrap();
    let md = tmpdir.path().join("prog.awk.md");
    // The first awk block is the program; its lines keep their numbers in errors.
    let text = "Swap the fields:\n\n```sh\nzawk '$2,$1'\n```\n\n```awk\n{ print $2, $1 }\n```\n\n```awk\n{ print }\n```\n";
    File::create(&md)
        .unwrap()
        .write_all(text.as_bytes())
        .unwrap();
    for backend_arg in BACKEND_ARGS {
        for args in [
            vec!["-f", md.to_str().unwrap()],
            vec![text],
            vec!["-e", text],
        ] {
            Command::cargo_bin("zawk")
                .unwrap()
                .arg(backend_arg)
                .args(&args)
                .write_stdin("a b\n")
                .assert()
                .success()
                .stdout("b a\n");
        }
    }
    let bad = tmpdir.path().join("bad.md");
    File::create(&bad)
        .unwrap()
        .write_all(b"x\n\n```zawk\nBEGIN { print (1 }\n```\n")
        .unwrap();
    let out = Command::cargo_bin("zawk")
        .unwrap()
        .arg("-f")
        .arg(&bad)
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&out.stderr).contains("bad.md:4:18"));
    let none = tmpdir.path().join("none.md");
    File::create(&none)
        .unwrap()
        .write_all(b"no code\n")
        .unwrap();
    Command::cargo_bin("zawk")
        .unwrap()
        .arg("-f")
        .arg(&none)
        .assert()
        .failure();
    Command::cargo_bin("zawk")
        .unwrap()
        .args(["fmt", md.to_str().unwrap()])
        .assert()
        .code(2);
    // Programs that are not Markdown are left alone.
    Command::cargo_bin("zawk")
        .unwrap()
        .arg("BEGIN { print \"```awk\" }")
        .assert()
        .success()
        .stdout("```awk\n");
}

#[test]
fn database_input_sqlite() {
    // A database URL is read like `-i csv -H`: `FI` maps the column names; after `#` is a table, or
    // SQL when it contains whitespace. NULL and BLOB values are empty.
    let tmp = tempdir().unwrap();
    let db = tmp.path().join("demo.db");
    let db = db.to_str().unwrap();
    let setup = format!(
        r#"BEGIN {{
        sqlite_execute("{db}", "CREATE TABLE user (nick VARCHAR, age INT, note TEXT, avatar BLOB)")
        sqlite_execute("{db}", "INSERT INTO user VALUES ('jackie', 30, 'a,b', x'0102'), ('linux', 42, NULL, NULL)")
    }}"#
    );
    Command::cargo_bin("zawk")
        .unwrap()
        .arg(setup)
        .assert()
        .success();
    let table = format!("sqlite://{}#user", db);
    let query = format!(
        "sqlite://{}#select nick, age * 2 as a2 from user where age > 35",
        db
    );
    let cases: &[(&str, &str, &str)] = &[
        (
            r#"{ print NR, NF, $FI["nick"], $FI["age"] + 1, "[" $3 "]", "[" $4 "]" }"#,
            &table,
            "1 4 jackie 31 [a,b] []\n2 4 linux 43 [] []\n",
        ),
        (
            r#"{ print $0 }"#,
            &table,
            "jackie,30,\"a,b\",\nlinux,42,,\n",
        ),
        (r#"{ print $FI["nick"], $FI["a2"] }"#, &query, "linux 84\n"),
    ];
    for (prog, input, out) in cases {
        for backend_arg in BACKEND_ARGS {
            Command::cargo_bin("zawk")
                .unwrap()
                .arg(String::from(*backend_arg))
                .arg(String::from(*prog))
                .arg(String::from(*input))
                .assert()
                .success()
                .stdout(String::from(*out));
        }
    }

    let run = |args: &[&str]| {
        let out = Command::cargo_bin("zawk")
            .unwrap()
            .args(args)
            .output()
            .unwrap();
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };

    // --summary
    let (ok, summary, err) = run(&[
        "-o",
        "markdown",
        "--summary",
        r#"NR == 1 { print "nick", "age" } { print $1, $2 }"#,
        &table,
    ]);
    assert!(ok, "{}", err);
    assert!(
        summary.contains("| age | number | 2 | 2 | 30 | 42 | 72 | 36 |"),
        "{}",
        summary
    );

    // inspect: the column types of the database
    let (ok, report, err) = run(&["inspect", "-o", "md", &table]);
    assert!(ok, "{}", err);
    assert!(report.contains("- Format: database"), "{}", report);
    assert!(report.contains("| $2 | age | INT |"), "{}", report);
    assert!(report.contains("| $4 | avatar | BLOB |"), "{}", report);
    assert!(report.contains("| jackie | 30 | a,b |  |"), "{}", report);

    // a missing table, or a URL without `#`, is fatal
    for bad in [
        format!("sqlite://{}#nosuch", db),
        format!("sqlite://{}", db),
    ] {
        let (ok, _, err) = run(&["{ print }", &bad]);
        assert!(!ok && err.contains("cannot read `sqlite://"), "{}", err);
    }
}

#[test]
fn xlsx_input() {
    // `.xlsx` files are read as `-i xlsx`: a sheet as CSV, `#name` selects the sheet (ignoring
    // case), and `-H` makes the first row the header.
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let demo = dir.join("demo.xlsx");
    let demo = demo.to_str().unwrap();
    let sheet2 = format!("{}#sheet2", demo);
    let cases: &[(&[&str], &str, &str)] = &[
        (&[], "{ print $1 }", "name\nJackie\nLove\n"),
        (&["-i", "xlsx"], "{ print $1 }", "id\n1\n2\n"),
        (
            &["-H"],
            r#"{ print NR, $FI["name"], $FI["age"] + 1 }"#,
            "1 Jackie 49\n2 Love 50\n",
        ),
        (
            &["-H"],
            r#"{ print $FI["nick"], $FI["status"] }"#,
            "Jackie 1\nLove 2\n",
        ),
    ];
    for (i, (args, prog, out)) in cases.iter().enumerate() {
        let file = if i == 0 || i == 2 {
            demo
        } else {
            sheet2.as_str()
        };
        for backend_arg in BACKEND_ARGS {
            Command::cargo_bin("zawk")
                .unwrap()
                .arg(String::from(*backend_arg))
                .args(*args)
                .arg(String::from(*prog))
                .arg(file)
                .assert()
                .success()
                .stdout(String::from(*out));
        }
    }
    let run = |args: &[&str]| {
        let out = Command::cargo_bin("zawk")
            .unwrap()
            .args(args)
            .output()
            .unwrap();
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };

    // --summary
    let (ok, summary, err) = run(&[
        "-H",
        "-o",
        "markdown",
        "--summary",
        r#"NR == 1 { print "name", "age" } { print $FI["name"], $FI["age"] }"#,
        demo,
    ]);
    assert!(ok, "{}", err);
    assert!(
        summary.contains("| age | number | 2 | 2 | 48 | 49 | 97 | 48.5 |"),
        "{}",
        summary
    );

    // inspect: the first row is the header
    let (ok, report, err) = run(&[
        "inspect",
        "-o",
        "md",
        &format!("{}/types.xlsx", dir.display()),
    ]);
    assert!(ok, "{}", err);
    assert!(
        report.contains("- Format: xlsx (read with `zawk -i xlsx -H"),
        "{}",
        report
    );
    assert!(report.contains("| $5 | active | BOOLEAN |"), "{}", report);
    // the sheets of the workbook are listed, the one read marked
    assert!(
        report.contains("- Sheets: types (read), offset\n"),
        "{}",
        report
    );
    assert!(
        report.contains("| Jackie | 1978-01-05 | 08:30:00 | 2024-01-05 13:45:10 | 1 | 1.5 | a,b |"),
        "{}",
        report
    );
    let (ok, report, err) = run(&["inspect", &format!("{}#offset", demo)]);
    assert!(!ok, "{}", report);
    assert!(err.contains("the sheets are Sheet1, Sheet2"), "{}", err);
    let (ok, report, err) = run(&["inspect", &format!("{}#Sheet2", demo)]);
    assert!(ok, "{}", err);
    assert!(
        report.contains("Sheets:  Sheet1, Sheet2 (read)\n"),
        "{}",
        report
    );

    let (ok, _, err) = run(&["{ print }", &format!("{}#nosuch", demo)]);
    assert!(
        !ok && err.contains("no sheet `nosuch' (the sheets are Sheet1, Sheet2)"),
        "{}",
        err
    );

    // A workbook mixed with other files, or read with -i csv/tsv, is converted per file rather
    // than read as raw ZIP bytes; the other files are read as CSV.
    let tmp = tempdir().unwrap();
    let csv = tmp.path().join("m.csv");
    std::fs::write(&csv, "\"a,b\",2\n").unwrap();
    let csv = csv.to_str().unwrap();
    let (ok, out, err) = run(&["{ print FNR, $1 }", demo, csv]);
    assert!(ok, "{}", err);
    assert_eq!(out, "1 name\n2 Jackie\n3 Love\n1 a,b\n");
    let (ok, out, err) = run(&["-i", "csv", "{ print $1, $3 }", demo]);
    assert!(ok, "{}", err);
    assert_eq!(out, "name age\nJackie 48\nLove 49\n");
    let (ok, out, err) = run(&["-i", "tsv", "-H", r#"{ print $FI["age"] }"#, demo]);
    assert!(ok, "{}", err);
    assert_eq!(out, "48\n49\n");
}

#[test]
fn warnings_respect_try_and_dedup() {
    // `fflush` of a name not open for output warns once (not once per record), sets ERRNO like
    // `close`, and is silent inside `try`; so are stdlib notices such as `snowflake`'s.
    let input = "a\n".repeat(50);
    for backend_arg in BACKEND_ARGS {
        let out = Command::cargo_bin("zawk")
            .unwrap()
            .arg(*backend_arg)
            .arg(r#"{ r = fflush("nope") } END { print r, ERRNO }"#)
            .write_stdin(input.clone())
            .assert()
            .success()
            .stdout("-1 fflush: `nope' is not an open file or pipe\n")
            .get_output()
            .stderr
            .clone();
        let err = String::from_utf8_lossy(&out);
        assert_eq!(
            err.matches("is not an open file or pipe").count(),
            1,
            "{err}"
        );

        Command::cargo_bin("zawk")
            .unwrap()
            .arg(*backend_arg)
            .arg(r#"BEGIN { print try fflush("nope") else "fb"; x = try snowflake(5000) else 0; print (x != 0) }"#)
            .assert()
            .success()
            .stdout("fb\n1\n")
            .stderr("");
    }
}

#[test]
fn json_booleans_are_text() {
    let prog = r#"BEGIN {
        j = "{\"t\":true,\"f\":false,\"a\":[true,false]}"
        o = from_json(j); a = from_json("[true,false]"); r = json_flatten(j); q = json_query(j, "$.a[*]")
        print o["t"], o["f"], a[1], a[2], r["t"], r["a[2]"], json_get(j, "t"), json_value(j, "$.f"), q[1], q[2]
        print mkbool(o["t"]), mkbool(o["f"]), (o["f"] == "true")
    }"#;
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .args([*backend_arg, prog])
            .assert()
            .success()
            .stdout("true false true false true false true false true false\n1 0 0\n");
    }
}

#[test]
fn json_flatten_paths() {
    let prog = r#"BEGIN {
        s = "{\"data\":{\"account\":{\"name\":\"Jackie\"}},\"status\":\"active\",\"metadata\":[{\"key\":\"x\",\"value\":\"y\"},{\"key\":\"x\",\"value\":\"z\"}]}"
        r = json_flatten(s); print length(r), r["data.account.name"], r["status"], r["metadata[1].key"], r["metadata[2].value"]
        r = json_flatten("{\"ok\":true,\"no\":false,\"n\":null,\"tags\":[],\"o\":{},\"m\":[[1,2],[3]],\"f\":1.5}")
        print r["ok"], r["no"], ("n" in r), length(r["n"]), r["tags"], r["o"], r["m[1][2]"], r["m[2][1]"], r["f"]
        r = json_flatten("[{\"a\":1},2]"); print length(r), r["[1].a"], r["[2]"]
        print length(json_flatten("")), length(json_flatten("42")), length(json_flatten("\"abc\""))
        r = json_flatten("{\"a.b\":1,\"a\":{\"b\":2},\"c[1]\":3,\"c\":[4]}"); print length(r), r["a\\.b"], r["a.b"], r["c\\[1\\]"], r["c[1]"]
    }"#;
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .args([*backend_arg, prog])
            .assert()
            .success()
            .stdout("6 Jackie active x z\ntrue false 1 0 [] {} 2 3 1.5\n2 1 2\n0 0 0\n4 1 2 3 4\n");
    }
}

#[test]
fn json_flatten_invalid_warns() {
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .args([*backend_arg, r#"BEGIN { r = json_flatten("{bad"); print length(r), (ERRNO ~ /^json_flatten: invalid JSON/) }"#])
            .assert()
            .success()
            .stdout("0 1\n");
    }
}

// `--null`: NULLs of database, JSON Lines and Parquet input are told apart from empty strings,
// and are written back as NULL by `-o tsv` (`\N`), `-o jsonl` and `-o parquet` (null).
#[test]
fn null_text() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("n.db");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TABLE t (a TEXT, b INT); INSERT INTO t VALUES (NULL, NULL), ('', 1);",
    )
    .unwrap();
    let url = format!("sqlite://{}#t", db.display());
    let parquet = dir.path().join("n.parquet");
    let jsonl = dir.path().join("n.jsonl");
    std::fs::write(&jsonl, "{\"a\":null,\"b\":\"\"}\n").unwrap();
    let null = ["--null", r"\N"];
    let header = r#"BEGIN{print "a","b:number"}{print $1,$2}"#;
    let cases: Vec<(Vec<&str>, &str, String)> = vec![
        // without --null, NULL is the empty string
        (
            vec!["-o", "jsonl"],
            header,
            "{\"a\":\"\",\"b\":null}\n{\"a\":\"\",\"b\":1}\n".into(),
        ),
        (
            vec![],
            r#"{print isnull($1), isnull("")}"#,
            "0 0\n0 0\n".into(),
        ),
        (
            [&null[..], &["-o", "jsonl"]].concat(),
            header,
            "{\"a\":null,\"b\":null}\n{\"a\":\"\",\"b\":1}\n".into(),
        ),
        (
            null.to_vec(),
            r#"{print isnull($1), isnull($2), "[" $1 "]"}"#,
            "1 1 [\\N]\n0 0 []\n".into(),
        ),
        (
            [&null[..], &["-o", "tsv"]].concat(),
            "{print $1,$2}",
            "\\N\t\\N\n\t1\n".into(),
        ),
        // a string that is not the --null text keeps its escaping
        (
            [&null[..], &["-o", "tsv"]].concat(),
            r#"END{print "\\\\N"}"#,
            "\\\\\\\\N\n".into(),
        ),
    ];
    for backend_arg in BACKEND_ARGS {
        for (args, prog, out) in &cases {
            Command::cargo_bin("zawk")
                .unwrap()
                .arg(String::from(*backend_arg))
                .args(args)
                .arg(*prog)
                .arg(&url)
                .assert()
                .success()
                .stdout(out.clone());
        }
        // Parquet: NULL in a STRING column, read back as null
        let out = Command::cargo_bin("zawk")
            .unwrap()
            .arg(String::from(*backend_arg))
            .args(null)
            .args([
                "-o",
                "parquet",
                r#"BEGIN{print "a","b:INT32"}{print $1,$2}"#,
            ])
            .arg(&url)
            .output()
            .unwrap();
        assert!(out.status.success());
        std::fs::write(&parquet, out.stdout).unwrap();
        Command::cargo_bin("zawk")
            .unwrap()
            .args(["-i", "parquet", "{print}"])
            .arg(&parquet)
            .assert()
            .success()
            .stdout("{\"a\":null,\"b\":null}\n{\"a\":\"\",\"b\":1}\n");
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(String::from(*backend_arg))
            .args(null)
            .args(["-i", "jsonl", r#"{print isnull($1), isnull($2)}"#])
            .arg(&jsonl)
            .assert()
            .success()
            .stdout("1 0\n");
        // query parameters: the --null text is bound as NULL
        let prog = format!(
            r#"BEGIN{{p[1]="\\N"; p[2]=""; sqlite_execute("{}", "insert into u values(?, ?)", p)}}"#,
            db.display()
        );
        conn.execute_batch("DROP TABLE IF EXISTS u; CREATE TABLE u (a TEXT, b TEXT);")
            .unwrap();
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(String::from(*backend_arg))
            .args(null)
            .arg(prog)
            .assert()
            .success();
        let row: (bool, String) = conn
            .query_row("SELECT a IS NULL, b FROM u", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(row, (true, String::new()));
    }
}

// `--stats`: run metrics as JSON on stderr. Header lines are neither input nor output records,
// invalid JSON lines are rejected, and `exit n` is reported.
#[test]
fn run_stats() {
    // the counts, without the timing fields
    fn counts(stderr: &[u8]) -> String {
        let line = String::from_utf8_lossy(stderr)
            .lines()
            .last()
            .unwrap_or_default()
            .to_string();
        let v: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert!(
            v["elapsed_secs"].is_number() && v["records_per_sec"].is_number(),
            "{}",
            line
        );
        format!(
            "{} {} {} {}",
            v["input_records"], v["output_records"], v["rejected_records"], v["exit_code"]
        )
    }
    let cases: &[(&[&str], &str, &str, &str)] = &[
        (
            &[],
            "$1 % 2 {print} END{printf \"a\\nb\\n\"}",
            "1\n2\n3\n4\n5\n",
            "5 5 0 0",
        ),
        (&[], "NR==2{exit 3}", "1\n2\n3\n", "2 0 0 3"),
        (
            &["-i", "csv", "-H"],
            "{print $FI[\"a\"]}",
            "a\n1\n2\n",
            "2 2 0 0",
        ),
        (
            &["-i", "jsonl", "-o", "jsonl"],
            "BEGIN{print \"a\"}{print $FI[\"a\"]}",
            "{\"a\":1}\nbad\n{\"a\":2}\n",
            "2 2 1 0",
        ),
    ];
    for backend_arg in BACKEND_ARGS {
        for (args, prog, input, expected) in cases {
            let out = Command::cargo_bin("zawk")
                .unwrap()
                .arg(String::from(*backend_arg))
                .arg("--stats")
                .args(*args)
                .arg(*prog)
                .write_stdin(*input)
                .output()
                .unwrap();
            assert_eq!(
                counts(&out.stderr),
                *expected,
                "{} {:?} {}",
                backend_arg,
                args,
                prog
            );
        }
    }
    // without --stats, nothing is written to stderr
    Command::cargo_bin("zawk")
        .unwrap()
        .arg("{print}")
        .write_stdin("1\n")
        .assert()
        .success()
        .stderr("");
}

#[test]
fn assert_without_message_prints_its_condition() {
    let dir = tempdir().unwrap();
    let file = dir.path().join("a.awk");
    std::fs::write(
        &file,
        "function f(n) {\n  assert(n > 0)\n}\nBEGIN { f(0) }\nEND { print 1 }\n",
    )
    .unwrap();
    for backend in BACKEND_ARGS {
        let out = Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend)
            .arg("-f")
            .arg(&file)
            .write_stdin("")
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2));
        assert!(out.stdout.is_empty());
        assert_eq!(
            String::from_utf8(out.stderr).unwrap(),
            format!("assertion failed: n > 0\n  --> {}:2:3\n", file.display())
        );
    }
    Command::cargo_bin("zawk")
        .unwrap()
        .arg("BEGIN { assert(1 == 1); print \"ok\" }")
        .assert()
        .success()
        .stdout("ok\n")
        .stderr("");
}

#[test]
fn assert_treats_small_floats_and_nan_as_true() {
    // A float condition is true unless it equals zero; it must not be truncated to an integer.
    for backend in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend)
            .arg("BEGIN { x = 0.5; assert(x, \"boom\"); assert(-0.25); assert(log(-1)); print \"ok\" }")
            .assert()
            .success()
            .stdout("ok\n");
        let out = Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend)
            .arg("BEGIN { x = -0.0; assert(x, \"zero\") }")
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&out.stderr).contains("zero"));
    }
}

#[test]
fn assert_eq_compares_and_reports_both_sides() {
    let cases: &[(&str, i32, &str, &str)] = &[
        (
            r#"BEGIN { assert_eq(1 + 1, 2); print "ok" }"#,
            0,
            "ok\n",
            "",
        ),
        (
            r#"BEGIN { assert_eq("a", "a", "m"); print "ok" }"#,
            0,
            "ok\n",
            "",
        ),
        (
            r#"BEGIN { assert_eq(1 + 1, 3) } END { print "end" }"#,
            2,
            "",
            "assertion `left == right` failed\n  left: 2\n right: 3\n  --> line 1, column 9\n",
        ),
        (
            r#"BEGIN { assert_eq("a", "b", "letters " 1) }"#,
            2,
            "",
            "assertion `left == right` failed: letters 1\n  left: a\n right: b\n  --> line 1, column 9\n",
        ),
        // Each side is evaluated once, also when printing a failure.
        (
            r#"function next_i() { return ++i } BEGIN { assert_eq(next_i(), 5) }"#,
            2,
            "",
            "assertion `left == right` failed\n  left: 1\n right: 5\n  --> line 1, column 42\n",
        ),
        // The hidden variables do not clash with those of the user, or across assertions.
        (
            r#"BEGIN { left = 7; assert_eq(left, 7); assert_eq("s", "s"); print left }"#,
            0,
            "7\n",
            "",
        ),
    ];
    for (prog, code, stdout, stderr) in cases {
        for backend in BACKEND_ARGS {
            Command::cargo_bin("zawk")
                .unwrap()
                .arg(backend)
                .arg(prog)
                .write_stdin("")
                .assert()
                .code(*code)
                .stdout(String::from(*stdout))
                .stderr(String::from(*stderr));
        }
    }
}

// Runs `zawk test` in `dir`, returning the exit code and stdout.
fn zawk_test(dir: &std::path::Path, args: &[&str]) -> (Option<i32>, String) {
    let out = Command::cargo_bin("zawk")
        .unwrap()
        .current_dir(dir)
        .arg("test")
        .args(args)
        .output()
        .unwrap();
    (out.status.code(), String::from_utf8(out.stdout).unwrap())
}

const PRICE_AWK: &str = r#"
BEGIN { print "the BEGIN rule ran"; exit 3 }
{ print "the main rule ran" }
END { print "the END rule ran"; exit 3 }
function discount(p) { return p * 0.9 }
function test_discount() {
    assert_eq(discount(100), 90)
    assert_eq(trim(" a "), "a", "trim should strip spaces")
}
function test_output_is_captured() { print "not shown when passing" }
"#;

#[test]
fn zawk_test_runs_only_the_test_functions() {
    let dir = tempdir().unwrap();
    std::fs::write(dir.path().join("price.awk"), PRICE_AWK).unwrap();
    let (code, out) = zawk_test(dir.path(), &["price.awk"]);
    assert_eq!(code, Some(0), "{out}");
    assert_eq!(
        out,
        "running 2 tests\n\
         test price.awk::test_discount ... ok\n\
         test price.awk::test_output_is_captured ... ok\n\
         \n\
         test result: ok. 2 passed; 0 failed; 0 filtered out\n"
    );
}

#[test]
fn zawk_test_filters_by_name() {
    let dir = tempdir().unwrap();
    std::fs::write(dir.path().join("price.awk"), PRICE_AWK).unwrap();
    let (code, out) = zawk_test(dir.path(), &["price.awk", "-k", "discount"]);
    assert_eq!(code, Some(0), "{out}");
    assert_eq!(
        out,
        "running 1 test\n\
         test price.awk::test_discount ... ok\n\
         \n\
         test result: ok. 1 passed; 0 failed; 1 filtered out\n"
    );
}

#[test]
fn zawk_test_finds_awk_files_in_directories() {
    let dir = tempdir().unwrap();
    let lib = dir.path().join("lib");
    std::fs::create_dir_all(lib.join("sub")).unwrap();
    std::fs::write(lib.join("b.awk"), "function test_b() { }\n").unwrap();
    std::fs::write(lib.join("sub/a.awk"), "function test_a() { }\n").unwrap();
    std::fs::write(lib.join("notes.txt"), "function test_txt() { }\n").unwrap();
    // A helper, not a test; a commented or quoted function header is not one either.
    std::fs::write(
        lib.join("c.awk"),
        "function helper() { }\n# function test_comment() { }\nBEGIN { s = \"function test_str() {\" }\n",
    )
    .unwrap();
    let (code, out) = zawk_test(dir.path(), &["lib"]);
    assert_eq!(code, Some(0), "{out}");
    let names: Vec<&str> = out.lines().filter(|l| l.starts_with("test ")).collect();
    assert_eq!(
        names,
        [
            "test lib/b.awk::test_b ... ok",
            "test lib/sub/a.awk::test_a ... ok",
            "test result: ok. 2 passed; 0 failed; 0 filtered out",
        ]
    );
}

#[test]
fn zawk_test_does_not_rerun_the_tests_of_included_files() {
    let dir = tempdir().unwrap();
    std::fs::write(dir.path().join("lib.awk"), "function test_lib() { }\n").unwrap();
    std::fs::write(
        dir.path().join("use.awk"),
        "@include \"lib.awk\"\nfunction test_use() { }\n",
    )
    .unwrap();
    let (code, out) = zawk_test(dir.path(), &["use.awk"]);
    assert_eq!(code, Some(0), "{out}");
    assert!(out.starts_with("running 1 test\n"), "{out}");
    assert!(out.contains("use.awk::test_use ... ok"), "{out}");
}

#[test]
fn zawk_test_reports_failures_and_keeps_going() {
    let dir = tempdir().unwrap();
    std::fs::write(
        dir.path().join("t.awk"),
        r#"function test_bad() {
    print "some output"
    assert_eq(1, 2)
}
function test_fatal() { x = 1 / 0 }
function test_exit() { exit 1 }
function test_good() { }
"#,
    )
    .unwrap();
    let (code, out) = zawk_test(dir.path(), &["t.awk"]);
    assert_eq!(code, Some(1), "{out}");
    assert!(out.contains("test t.awk::test_bad ... FAILED\n"), "{out}");
    assert!(out.contains("test t.awk::test_fatal ... FAILED\n"), "{out}");
    assert!(out.contains("test t.awk::test_exit ... FAILED\n"), "{out}");
    assert!(out.contains("test t.awk::test_good ... ok\n"), "{out}");
    assert!(out.contains("---- t.awk::test_bad ----\n"), "{out}");
    assert!(out.contains("some output\n"), "{out}");
    assert!(
        out.contains("  left: 1\n right: 2\n  --> t.awk:3:5\n"),
        "{out}"
    );
    assert!(out.contains("division by zero"), "{out}");
    assert!(
        out.ends_with("test result: FAILED. 1 passed; 3 failed; 0 filtered out\n"),
        "{out}"
    );
}

#[test]
fn zawk_test_reports_files_that_do_not_compile() {
    let dir = tempdir().unwrap();
    std::fs::write(dir.path().join("t.awk"), "function test_a() { x = }\n").unwrap();
    let (code, out) = zawk_test(dir.path(), &["t.awk"]);
    assert_eq!(code, Some(1), "{out}");
    assert!(out.contains("syntax error"), "{out}");
}

#[test]
fn zawk_test_rejects_a_missing_path() {
    let dir = tempdir().unwrap();
    let out = Command::cargo_bin("zawk")
        .unwrap()
        .current_dir(dir.path())
        .args(["test", "no/such.awk"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(
        String::from_utf8(out.stderr)
            .unwrap()
            .contains("no/such.awk"),
    );
}

#[test]
fn fmt_keeps_assertions() {
    let dir = tempdir().unwrap();
    let file = dir.path().join("a.awk");
    std::fs::write(
        &file,
        "function test_a(  x){x=1;assert(x>0);assert_eq(x,1,\"m\")}\n",
    )
    .unwrap();
    let out = Command::cargo_bin("zawk")
        .unwrap()
        .arg("fmt")
        .arg(&file)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(
        String::from_utf8(out.stdout)
            .unwrap()
            .contains("assert_eq(x, 1, \"m\")")
    );
}

#[test]
fn fmt_keeps_include_lines() {
    let dir = tempdir().unwrap();
    let file = dir.path().join("m.awk");
    // The included file does not exist: `fmt` does not load it.
    std::fs::write(&file, "@include \"missing.awk\"\nBEGIN{print 1}\n").unwrap();
    let fmt = |args: &[&str]| {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg("fmt")
            .args(args)
            .arg(&file)
            .output()
            .unwrap()
    };
    let formatted = "@include \"missing.awk\"\nBEGIN {\n    print 1\n}\n";
    let out = fmt(&[]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(String::from_utf8(out.stdout).unwrap(), formatted);
    assert_eq!(fmt(&["--check"]).status.code(), Some(1));
    assert!(fmt(&["-w"]).status.success());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), formatted);
    assert_eq!(fmt(&["--check"]).status.code(), Some(0));
}

#[test]
fn numeric_literal_digit_separators() {
    let run = |prog: &str| {
        let out = Command::cargo_bin("zawk")
            .unwrap()
            .args(["-v", "s=1_000", prog])
            .output()
            .unwrap();
        assert!(out.status.success(), "{prog}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    for (prog, expected) in [
        ("BEGIN { print 1_000_000 }", "1000000\n"),
        ("BEGIN { print -1_000 }", "-1000\n"),
        ("BEGIN { print 1_000.5 + 1e3 }", "2000.5\n"),
        ("BEGIN { print 1_0.0_5 + 1e0_1 + .2_5 }", "20.3\n"),
        ("BEGIN { print 0xFF_FF, 0Xf_f }", "65535 255\n"),
        (
            "BEGIN { print 100_000_000_000_000_000_000 }",
            "100000000000000000000\n",
        ),
        ("BEGIN { for (i in 1_000..1_001) print i }", "1000\n"),
        (
            "BEGIN { print match 1_000 { 1_000 => \"yes\", _ => \"no\" } }",
            "yes\n",
        ),
        // A separator needs a digit on both sides: `_` starts a name otherwise.
        ("BEGIN { _ = 7; print 1_ }", "17\n"),
        ("BEGIN { __2 = 7; print 1__2 }", "17\n"),
        ("BEGIN { _x = 7; print 1_x }", "17\n"),
        ("BEGIN { _ = 7; print 0xF_ }", "157\n"),
        ("BEGIN { e_1 = 7; print 1e_1 }", "17\n"),
        // Strings are not literals.
        ("BEGIN { print \"1_000\" + 0, s + 0 }", "1 1\n"),
    ] {
        assert_eq!(run(prog), expected, "{prog}");
    }
}

#[test]
fn fmt_keeps_digit_separators() {
    let dir = tempdir().unwrap();
    let file = dir.path().join("sep.awk");
    std::fs::write(&file, "BEGIN { print 1_000.5, 0xFF_FF }\n").unwrap();
    let out = Command::cargo_bin("zawk")
        .unwrap()
        .arg("fmt")
        .arg(&file)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(
        String::from_utf8(out.stdout)
            .unwrap()
            .contains("1_000.5, 0xFF_FF")
    );
}

/// Runs `prog` from a file and returns its exit code and stderr, with the file name as `prog.awk`.
fn run_failing(backend: &str, envs: &[(&str, &str)], args: &[&str], prog: &str) -> (i32, String) {
    let dir = tempdir().unwrap();
    let path = dir.path().join("prog.awk");
    std::fs::write(&path, prog).unwrap();
    let mut cmd = Command::cargo_bin("zawk").unwrap();
    cmd.arg(backend).args(args).arg("-f").arg(&path);
    for (name, value) in envs {
        cmd.env(name, value);
    }
    let output = cmd.output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    (
        output.status.code().unwrap(),
        stderr.replace(path.to_str().unwrap(), "prog.awk"),
    )
}

#[test]
fn runtime_errors_have_locations() {
    let cases: &[(&str, &str)] = &[
        (
            "function g(x) { return 1/x }\nBEGIN { print g(0) }\n",
            "zawk: fatal: prog.awk:1:25: division by zero attempted\n    function g(x) { return 1/x }\n                            ^\n",
        ),
        (
            "BEGIN {\n  a = 1\n  a = a % 0\n}\n",
            "zawk: fatal: prog.awk:3:9: division by zero attempted in `%'\n      a = a % 0\n            ^\n",
        ),
        // Each of the two divisions in one function is reported at its own location.
        (
            "BEGIN {\n  x = 1\n  print 1 / x\n  x = 0\n  print 2 / x\n}\n",
            "zawk: fatal: prog.awk:5:11: division by zero attempted\n      print 2 / x\n              ^\n",
        ),
        (
            "BEGIN {\n  x = 9007199254740992\n  while (x > 0)\n    x = x + 9007199254740992\n}\n",
            "zawk: fatal: prog.awk:4:11: integer overflow",
        ),
        (
            "BEGIN {\n  x = -1\n  y = 1\n  $x = y\n}\n",
            "zawk: fatal: prog.awk:4:3: attempt to access field -1\n",
        ),
        // A failure inside a function of the runtime.
        (
            "BEGIN {\n  a = 1\n  print seq(1, 0, 5)\n}\n",
            "zawk: fatal: prog.awk:3:9: ",
        ),
        // A pattern, not an action.
        (
            "BEGIN { z = 0 }\n1 / z { print }\n",
            "zawk: fatal: prog.awk:2:3: division by zero attempted\n",
        ),
    ];
    for backend in BACKEND_ARGS {
        for (prog, expected) in cases {
            let (code, stderr) = run_failing(backend, &[], &["Cargo.toml"], prog);
            assert_eq!(code, 2, "{backend} {prog}: {stderr}");
            assert!(
                stderr.starts_with(expected),
                "{backend} {prog}: expected {expected:?}, got {stderr:?}"
            );
        }
    }
}

#[test]
fn input_errors_are_not_located_at_the_last_statement() {
    for backend in BACKEND_ARGS {
        let (code, stderr) = run_failing(backend, &[], &["/nonexistent/file"], "{ print }\n");
        assert_eq!(code, 2, "{backend}: {stderr}");
        assert!(
            stderr.starts_with("zawk: fatal: cannot open file"),
            "{backend}: {stderr}"
        );
    }
}

#[test]
fn backtrace_lists_the_calls() {
    let prog =
        "function g(x) { return 1/x }\nfunction h(x) { return g(x) }\n\nBEGIN { print h(0) }\n";
    let expected = "stack backtrace:\n   0: g at prog.awk:1:25\n   1: h at prog.awk:2:24\n   2: BEGIN at prog.awk:4:15\n";
    for backend in BACKEND_ARGS {
        let (_, plain) = run_failing(backend, &[], &[], prog);
        assert!(!plain.contains("stack backtrace"), "{backend}: {plain}");
        let (code, traced) = run_failing(backend, &[("ZAWK_BACKTRACE", "1")], &[], prog);
        assert_eq!(code, 2, "{backend}: {traced}");
        assert!(traced.ends_with(expected), "{backend}: {traced:?}");
    }
}

#[test]
fn backtrace_of_main_loop_after_returning_calls() {
    let prog = "function f(x) { return x + 1 }\n{ f(1); print 1 / 0 + $1 }\n";
    for backend in BACKEND_ARGS {
        let dir = tempdir().unwrap();
        let data = dir.path().join("data.txt");
        std::fs::write(&data, "1\n").unwrap();
        let (_, traced) = run_failing(
            backend,
            &[("ZAWK_BACKTRACE", "1")],
            &[data.to_str().unwrap()],
            prog,
        );
        assert!(
            traced.ends_with("stack backtrace:\n   0: main at prog.awk:2:17\n"),
            "{backend}: {traced:?}"
        );
    }
}

#[test]
fn assert_with_message_reports_its_location() {
    let prog = "function f(n) {\n  assert(n > 0, \"bad\")\n}\nBEGIN { f(0) }\n";
    for backend in BACKEND_ARGS {
        let (code, stderr) = run_failing(backend, &[], &[], prog);
        assert_eq!(code, 2, "{backend}: {stderr}");
        assert_eq!(stderr, "bad\n  --> prog.awk:2:3\n", "{backend}");
    }
}

#[test]
fn parallel_runtime_errors_name_the_worker_and_file() {
    let dir = tempdir().unwrap();
    let data = dir.path().join("data.txt");
    std::fs::write(&data, "0\n").unwrap();
    let data = data.to_str().unwrap();
    for backend in BACKEND_ARGS {
        // Files are read whole by one worker: FNR is a line of the file.
        let (code, stderr) = run_failing(backend, &[], &["-pf", "-j2", data], "{ print 1 / $1 }\n");
        assert_eq!(code, 2, "{backend}: {stderr}");
        assert!(
            stderr.contains(&format!("{data}:1\n")),
            "{backend}: {stderr}"
        );
        assert!(stderr.contains("worker "), "{backend}: {stderr}");
        // Workers count the records of the chunks they read: FNR is not a line of the file.
        let (code, stderr) = run_failing(backend, &[], &["-pr", "-j2", data], "{ print 1 / $1 }\n");
        assert_eq!(code, 2, "{backend}: {stderr}");
        assert!(stderr.contains("worker "), "{backend}: {stderr}");
        assert!(
            !stderr.contains(&format!("{data}:1")),
            "{backend}: {stderr}"
        );
    }
}

#[test]
fn bitwise_negative_values_fail() {
    let progs = [
        r#"BEGIN { print compl(-1) }"#,
        r#"BEGIN { print and(-1, 1) }"#,
        r#"BEGIN { print and(1, -1) }"#,
        r#"BEGIN { print or(-1, 1) }"#,
        r#"BEGIN { print xor(1, -0.5) }"#,
        r#"BEGIN { print lshift(1, -1) }"#,
        r#"BEGIN { print lshift(-1, 1) }"#,
        r#"BEGIN { print rshift(1, -1) }"#,
        r#"BEGIN { print rshift(-1, 1) }"#,
        r#"BEGIN { print rshiftl(1, -1) }"#,
        r#"BEGIN { print and("-1", 1) }"#,
        r#"BEGIN { x = -1; print and(x, 1) }"#,
        r#"BEGIN { print and(-(2^64), 1) }"#,
        // The result is not used.
        r#"BEGIN { and(-1, 1) }"#,
        r#"BEGIN { x = compl(-1) }"#,
    ];
    for backend_arg in BACKEND_ARGS {
        for prog in progs {
            let output = Command::cargo_bin("zawk")
                .unwrap()
                .args([*backend_arg, prog])
                .output()
                .unwrap();
            assert_eq!(output.status.code(), Some(2), "{} {}", backend_arg, prog);
            assert!(output.stdout.is_empty());
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                stderr.contains("negative value is not allowed in a bitwise function"),
                "{} {}: {}",
                backend_arg,
                prog,
                stderr
            );
        }
    }
}

#[test]
fn xlsx_output() {
    // -o xlsx writes one sheet: the first record is the header, values keep their type, and a
    // CSV record printed as is (`print`) is split into its fields.
    let tmpdir = tempdir().unwrap();
    let csv = tmpdir.path().join("in.csv");
    std::fs::write(&csv, "id,name,zip\n1,\"Doe, J\",007\n2,Love,\n").unwrap();
    let out = tmpdir.path().join("out.xlsx");
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .args([backend_arg, "-icsv", "-oxlsx", "--out-file"])
            .arg(&out)
            .arg("{ print }")
            .arg(&csv)
            .assert()
            .success();
        Command::cargo_bin("zawk")
            .unwrap()
            .args(["-H", "-ocsv", r#"{ print $1 + 1, $2, $3, typeof($1) }"#])
            .arg(&out)
            .assert()
            .success()
            .stdout("2,\"Doe, J\",007,strnum\n3,Love,,strnum\n");
    }
    // Column types from :TYPE suffixes; the output is not written to a terminal.
    Command::cargo_bin("zawk")
        .unwrap()
        .args(["-oxlsx", "--out-file"])
        .arg(&out)
        .arg(r#"BEGIN { print "zip:string", "ok:boolean" } { print $1, $2 }"#)
        .write_stdin("12345 yes\n")
        .assert()
        .success();
    Command::cargo_bin("zawk")
        .unwrap()
        .args(["-H", "-ocsv", "{ print $1, $2 }"])
        .arg(&out)
        .assert()
        .success()
        .stdout("12345,1\n");
}

// With `\r\n` line endings, `$0` drops the `\r` like the fields do (as gawk `--csv` does), in
// serial and parallel mode, for CSV and TSV.
#[test]
fn csv_crlf_record_drops_cr() {
    let prog = r#"{print length($0), ($0 ~ /b$/), length($NF)}"#;
    for backend_arg in BACKEND_ARGS {
        for extra in [&[][..], &["-pr", "-j2"][..]] {
            for (fmt, input) in [("csv", "a,b\r\n\"x\",2\r\n"), ("tsv", "a\tb\r\nx\t2\r\n")] {
                let expected = if fmt == "csv" {
                    "3 1 1\n5 0 1\n"
                } else {
                    "3 1 1\n3 0 1\n"
                };
                Command::cargo_bin("zawk")
                    .unwrap()
                    .args([*backend_arg, "-i", fmt])
                    .args(extra)
                    .arg(prog)
                    .write_stdin(input)
                    .assert()
                    .stdout(expected);
            }
        }
    }
}

#[test]
fn inspect_and_llm_last_rows() {
    let tmpdir = tempdir().unwrap();
    let write_csv = |name: &str, rows: usize| {
        let mut text = String::from("id,name\n");
        for i in 1..=rows {
            text.push_str(&format!("{},n{}\n", i, i));
        }
        let path = tmpdir.path().join(name);
        std::fs::write(&path, text).unwrap();
        path.to_str().unwrap().to_string()
    };
    let run = |args: &[&str]| {
        let out = Command::cargo_bin("zawk")
            .unwrap()
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    let big = write_csv("big.csv", 60);
    let small = write_csv("small.csv", 50);

    // inspect: the last 10 rows only with more than 50 rows, all read.
    let report = run(&["inspect", "-o", "md", &big]);
    assert!(
        report
            .contains("## Sample (last 10 rows)\n\n| id | name |\n| ---: | --- |\n| 51 | n51 |\n"),
        "{}",
        report
    );
    assert!(report.contains("| 60 | n60 |\n\n## Summary"), "{}", report);
    let report = run(&["inspect", &small]);
    assert!(!report.contains("last 10 rows"), "{}", report);
    let report = run(&["inspect", "--max-rows", "55", &big]);
    assert!(!report.contains("last 10 rows"), "{}", report);

    // llm: the last raw lines; 50 data rows after the header line are not enough.
    let prompt = run(&["llm", "-i", "csv", "-H", &big]);
    assert!(
        prompt.contains("Last 10 lines (the raw text of the file):\n\n```text\n51,n51\n"),
        "{}",
        prompt
    );
    let prompt = run(&["llm", "-i", "csv", "-H", &small]);
    assert!(!prompt.contains("Last 10 lines"), "{}", prompt);
    // Plain text lines.
    let prompt = run(&["llm", &big]);
    assert!(prompt.contains("\n60,n60\n```"), "{}", prompt);
}

#[test]
fn function_param_extension_ops_by_value() {
    // `??=`, `gensub` and in-place builtins on a scalar parameter only change the callee's copy,
    // whatever the type of the argument (string, number, field); arrays are passed by reference.
    let prog = r##"function d(s) { s ??= "dflt"; return s }
function e(s) { s ??= 5; s++; return s }
function g(s) { gsub(/[0-9]/, "#", s); s = gensub(/#/, "<&>", 1, s); return s }
function k(arr) { arr["new"] = 1; sub(/a/, "X", arr["s"]) }
BEGIN { u = ""; z = 0; t = "aa"; n = 123; f = 2.5
    print d(u), d(z), d(t), d(), "[" u "]", z, t
    print e(u), e(z), e(7), "[" u "]", z
    print g(n), g(f), g(t), n, f, t
    m["s"] = "abc"; k(m); print m["s"], ("new" in m)
}
{ print d($1), g($1), g($0), $0 }"##;
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .args([*backend_arg, prog])
            .write_stdin("0 x1\n")
            .assert()
            .success()
            .stdout(concat!(
                "dflt dflt aa dflt [] 0 aa\n",
                "6 6 8 [] 0\n",
                "<#>## <#>.# aa 123 2.5 aa\n",
                "Xbc 1\n",
                "dflt <#> <#> x# 0 x1\n",
            ));
    }
}

/// Parses every line of `out` as JSON, failing with the line on invalid JSON.
fn json_lines(out: &[u8]) -> Vec<serde_json::Value> {
    String::from_utf8_lossy(out)
        .lines()
        .map(|line| {
            serde_json::from_str(line).unwrap_or_else(|e| panic!("invalid JSON {:?}: {}", line, e))
        })
        .collect()
}

#[test]
fn json_output_is_valid() {
    // to_json() and -o jsonl only write valid JSON, as a strict parser (serde_json) reads it:
    // non-finite numbers are null (or strings for :auto values, which are written as they are
    // spelled), and large or negative-zero numbers are numbers.
    let prog = r#"BEGIN {
    inf = 1e308 * 10; nan = log(-1)
    split("inf -inf nan -0 0 1e300 5e-324 9007199254740993 18446744073709551616 -9223372036854775809", s, " ")
    print to_json(inf); print to_json(-inf); print to_json(nan); print to_json(-0); print to_json(-0.0)
    print to_json(2^63); print to_json(-2^63); print to_json(1e300); print to_json(1e-300); print to_json(2^64)
    print to_json("a\"\\\n\t\001\177é")
    f["inf"] = inf; f["nan"] = nan; f["nz"] = -0.0; f["big"] = 2^70; print to_json(f)
    i[1] = 2^62; i[2] = -2^62; print to_json(i)
    for (k = 1; k <= 10; k++) m[s[k]] = s[k]; print to_json(m)
    for (k = 1; k <= 10; k++) l[k] = s[k] + 0; print to_json(l)
}"#;
    for backend_arg in BACKEND_ARGS {
        let out = Command::cargo_bin("zawk")
            .unwrap()
            .args([*backend_arg, prog])
            .output()
            .unwrap();
        assert!(out.status.success());
        let values = json_lines(&out.stdout);
        assert_eq!(values.len(), 15);
        for v in &values[..3] {
            assert_eq!(*v, serde_json::Value::Null);
        }
    }
    let input = "inf\n-inf\nnan\n-nan\n1e999\n-1e999\n-0\n-0.0\n99999999999999999999\n\
                 -9223372036854775809\n1e300\n5e-324\n1E5\n0x10\n007\n\n\x01\"\\\n";
    for backend_arg in BACKEND_ARGS {
        for infer in [false, true] {
            let mut cmd = Command::cargo_bin("zawk").unwrap();
            cmd.args([*backend_arg, "-ojsonl"]);
            if infer {
                cmd.arg("--infer-types");
            }
            let out = cmd
                .arg(r#"BEGIN { print "n:number", "b:boolean", "a:auto", "s" } { print $0, $0, $0, $0 }"#)
                .write_stdin(input)
                .output()
                .unwrap();
            assert!(out.status.success());
            let rows = json_lines(&out.stdout);
            assert_eq!(rows.len(), 17);
            // Overflowing numbers are not finite: null as :number, kept as text by :auto.
            assert_eq!(rows[4]["n"], serde_json::Value::Null);
            assert_eq!(rows[4]["a"], "1e999");
            assert_eq!(rows[5]["a"], "-1e999");
            // Large integers keep their digits (serde_json reads them as f64).
            let text = String::from_utf8_lossy(&out.stdout);
            let line = text.lines().nth(8).unwrap();
            assert!(line.contains(r#""a":99999999999999999999"#), "{}", line);
            assert!(rows[8]["a"].is_number());
            assert_eq!(rows[13]["a"], "0x10");
            if infer {
                assert!(rows[6]["s"].is_number() && rows[7]["s"].is_number());
            }
        }
    }
}

#[test]
fn parallel_printf_lines_not_torn() {
    // A line built by several writes must reach the shared output in one piece: batches of the
    // workers of -p are sent to the writer thread up to their last newline only.
    let tmpdir = tempdir().unwrap();
    let input = tmpdir.path().join("in.txt");
    let mut file = File::create(&input).unwrap();
    for i in 0..1_000_000 {
        writeln!(file, "{}", i).unwrap();
    }
    drop(file);
    let out = tmpdir.path().join("out.txt");
    for to_file in [false, true] {
        let redirect = if to_file { " > out" } else { "" };
        let prog = format!(
            r#"{{ printf "%s", "X" PID{r}; printf "%s\n", "Y" PID{r} }}"#,
            r = redirect
        );
        let mut cmd = Command::cargo_bin("zawk").unwrap();
        cmd.args(["-pr", "-j8", "-v"])
            .arg(format!("out={}", out.display()))
            .arg(prog)
            .arg(&input);
        let stdout = cmd.assert().success().get_output().stdout.clone();
        let text = if to_file {
            read_to_string(&out).unwrap()
        } else {
            String::from_utf8(stdout).unwrap()
        };
        let mut lines = 0;
        for line in text.lines() {
            lines += 1;
            let (x, y) = line
                .strip_prefix('X')
                .and_then(|l| l.split_once('Y'))
                .unwrap_or_else(|| panic!("torn line: {:?}", line));
            assert_eq!(x, y, "torn line: {:?}", line);
        }
        assert_eq!(lines, 1_000_000);
    }
}

#[test]
fn join_fields_bad_index_and_empty_record() {
    for backend_arg in BACKEND_ARGS {
        // the error names the out-of-range index, whichever one it is
        for (prog, bad) in [
            ("{print join_fields(2, -1)}", "-1"),
            ("{print join_fields(0, 3)}", "0"),
            ("{print join_csv(1, 0)}", "0"),
        ] {
            let out = Command::cargo_bin("zawk")
                .unwrap()
                .arg(String::from(*backend_arg))
                .arg(prog)
                .write_stdin("a b c d e\n")
                .assert()
                .failure()
                .get_output()
                .stderr
                .clone();
            let err = String::from_utf8_lossy(&out);
            assert!(
                err.contains(&format!("smallest joinable column is 1, got {bad}")),
                "{prog}: {err}"
            );
        }
        // no fields to join: in BEGIN, and for an empty record
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(String::from(*backend_arg))
            .arg(r#"BEGIN{print "[" join_fields(1, 2) "]"} {print "[" join_fields(1, 3) "]" join_tsv(1, 2) "|"}"#)
            .write_stdin("\n")
            .assert()
            .success()
            .stdout("[]\n[]|\n");
    }
}

#[test]
fn multibyte_single_char_separator_ignorecase() {
    // As in gawk, only single-byte FS/RS/split separators skip IGNORECASE; a single multibyte
    // character goes through the regex engine, so IGNORECASE applies to it.
    let cases = [
        (
            r#"BEGIN { IGNORECASE = 1; print split("AÉBÉC", a, "é") }"#,
            "",
            "3\n",
        ),
        (r#"BEGIN { print split("AÉBéC", a, "é") }"#, "", "2\n"),
        (
            r#"BEGIN { IGNORECASE = 1; n = split("AÉBéC", a, "é", s); print n, s[1], s[2] }"#,
            "",
            "3 É é\n",
        ),
        (
            r#"BEGIN { IGNORECASE = 1; FS = "é" } { print NF }"#,
            "AÉBéC\n",
            "3\n",
        ),
        (r#"BEGIN { FS = "é" } { print NF }"#, "AÉBéC\n", "2\n"),
        (
            r#"BEGIN { IGNORECASE = 1; FS = "x" } { print NF }"#,
            "aXbxc\n",
            "2\n",
        ),
        (
            r#"BEGIN { IGNORECASE = 1; RS = "é" } { print }"#,
            "aÉbéc",
            "a\nb\nc\n",
        ),
        (r#"BEGIN { RS = "é" } { print }"#, "aÉbéc", "aÉb\nc\n"),
    ];
    for backend_arg in BACKEND_ARGS {
        for opt in ["-O0", "-O3"] {
            for (prog, input, expected) in cases {
                Command::cargo_bin("zawk")
                    .unwrap()
                    .args([*backend_arg, opt, prog])
                    .write_stdin(input)
                    .assert()
                    .success()
                    .stdout(expected);
            }
        }
    }
}

#[test]
fn last_index_respects_ignorecase() {
    // last_index() folds case under IGNORECASE, like index().
    let cases = [
        (
            r#"BEGIN { IGNORECASE = 1; print index("ABCABC", "b"), last_index("ABCABC", "b") }"#,
            "2 5\n",
        ),
        (
            r#"BEGIN { print index("ABCABC", "b"), last_index("ABCABC", "b") }"#,
            "0 0\n",
        ),
        (
            r#"BEGIN { IGNORECASE = 1; print last_index("éxÉyé!", "É"), last_index("aXbx", "zz") }"#,
            "5 0\n",
        ),
        (r#"BEGIN { print last_index("éxÉyé!", "É") }"#, "3\n"),
    ];
    for backend_arg in BACKEND_ARGS {
        for opt in ["-O0", "-O3"] {
            for (prog, expected) in cases {
                Command::cargo_bin("zawk")
                    .unwrap()
                    .args([*backend_arg, opt, prog])
                    .assert()
                    .success()
                    .stdout(expected);
            }
        }
    }
}

#[test]
fn field_count_limits() {
    // `NF = n` and `$n = ...` must fail cleanly instead of panicking on capacity overflow or
    // getting the process OOM-killed, both for literals and for sizes read from the input.
    assert_fatal(
        r#"BEGIN { NF = 1e15 }"#,
        "NF = 1000000000000000 is too large",
    );
    assert_fatal(r#"BEGIN { NF = 1e12 }"#, "NF = 1000000000000 is too large");
    assert_fatal(
        r#"BEGIN { $(1e12) = "x" }"#,
        "assignment to $1000000000000 is too large",
    );
    for backend_arg in BACKEND_ARGS {
        for (fmt, input) in [
            (None, "1e20\n"),
            (Some("csv"), "1e20\n"),
            (Some("tsv"), "1e20\n"),
            (Some("jsonl"), "[1e20]\n"),
        ] {
            for prog in [r#"{ NF = $1 }"#, r#"{ $($1) = "x" }"#] {
                let mut cmd = Command::cargo_bin("zawk").unwrap();
                cmd.arg(String::from(*backend_arg));
                if let Some(fmt) = fmt {
                    cmd.arg("-i").arg(fmt);
                }
                let output = cmd.arg(prog).write_stdin(input).output().unwrap();
                let stderr = String::from_utf8_lossy(&output.stderr);
                assert_eq!(
                    output.status.code(),
                    Some(2),
                    "{} {:?} {}: {}",
                    backend_arg,
                    fmt,
                    prog,
                    stderr
                );
                assert!(
                    stderr.contains("is too large (maximum 67108864 fields)"),
                    "{} {:?} {}: {}",
                    backend_arg,
                    fmt,
                    prog,
                    stderr
                );
            }
        }
        // Sizes within the limit still work.
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(String::from(*backend_arg))
            .arg(r#"{ NF = 5; $8 = "x"; print NF }"#)
            .write_stdin("a b\n")
            .assert()
            .success()
            .stdout("8\n");
    }
}

#[test]
fn uninit_numeric_var_compared_with_string() {
    // A numeric variable read before its first assignment is the uninitialized value: "" when
    // compared with a string and 0 when compared with a number or a numeric strnum.
    let cases = [
        (r#"BEGIN { if (0) a = 1; s = ""; print (s == a), (a == s) }"#, "", "1 1\n"),
        (r#"BEGIN { if (0) a = 1; s = "0"; print (s == a), (a < s) }"#, "", "0 1\n"),
        (r#"BEGIN { if (0) a = 1; print "[" a "]", (a < 1) }"#, "", "[] 1\n"),
        (r#"BEGIN { s = ""; a = 0; print (s == a); a = 1; s = "1"; print (s == a) }"#, "", "0\n1\n"),
        (
            r#"{ print ($4 == a), ($4 < a), (a < $4); if (0) a = 1 }"#,
            "a b c\na b c 0\na b c x\n",
            "1 0 0\n1 0 0\n0 0 1\n",
        ),
    ];
    for backend_arg in BACKEND_ARGS {
        for (prog, input, expected) in cases {
            Command::cargo_bin("zawk")
                .unwrap()
                .arg(String::from(*backend_arg))
                .arg(prog)
                .write_stdin(input)
                .assert()
                .success()
                .stdout(String::from(expected));
        }
    }
}

#[test]
fn uninit_var_assigned_conditional() {
    // `x = c ? t : f` assigns `t` or `f`: the branch taken decides whether `x` is still the
    // uninitialized value (an unset variable or a call returning no value).
    let cases = [
        (r#"BEGIN { a = 0 ? 3 : b; print "[" a "]" }"#, "", "[]\n"),
        (r#"function g() { return } BEGIN { a = 0 ? 3 : g(); print "[" a "]" }"#, "", "[]\n"),
        (r#"BEGIN { if (0) b = 1; a = 0 ? 3 : b; print "[" a "]" }"#, "", "[]\n"),
        (r#"BEGIN { a = 1 ? 3 : b; print "[" a "]" }"#, "", "[3]\n"),
        (r#"BEGIN { b = 5; a = 0 ? 3 : b; print "[" a "]" }"#, "", "[5]\n"),
        (r#"BEGIN { a = 0 ? 3 : 1 ? c : 4; print "[" a "]", typeof(a) }"#, "", "[] unassigned\n"),
        (r#"BEGIN { a = 0 ? 3 : q[1]; print "[" a "]" }"#, "", "[]\n"),
        (r#"{ a = NR % 2 ? $1 : b; print "[" a "]" }"#, "x\ny\n", "[x]\n[]\n"),
    ];
    for backend_arg in BACKEND_ARGS {
        for (prog, input, expected) in cases {
            Command::cargo_bin("zawk")
                .unwrap()
                .arg(String::from(*backend_arg))
                .arg(prog)
                .write_stdin(input)
                .assert()
                .success()
                .stdout(String::from(expected));
        }
    }
}

#[test]
fn uninit_var_later_assigned_string() {
    // A variable also assigned a string elsewhere is still tracked: before its first assignment
    // it reads as "" where a string is expected, whatever later assignments store.
    let cases = [
        (r#"BEGIN { if (0) b = 1; print "[" b "]"; b = "x" }"#, "", "[]\n"),
        (r#"BEGIN { if (0) b = 1; print "[" b "]"; b = "x"; print "[" b "]" }"#, "", "[]\n[x]\n"),
        (r#"BEGIN { if (0) b = 1.5; printf "[%s]\n", b; b = "x" }"#, "", "[]\n"),
        (r#"BEGIN { if (0) b = 1; print length(b), (b == ""), (b == 0); b = "x" }"#, "", "0 1 1\n"),
        (r#"BEGIN { if (0) b = 1; c = b; print "[" c "]"; b = "x" }"#, "", "[]\n"),
        (r#"BEGIN { b = 1; print "[" b "]"; b = "x"; print b }"#, "", "[1]\nx\n"),
        (r#"{ if (0) b = 1; print "[" b "]"; b = $1 }"#, "p\nq\n", "[]\n[p]\n"),
        // Both operands tracked: each one's flag decides.
        (r#"BEGIN { if (0) a = 1; s = ""; print (s == a), (a == s), (a < s) }"#, "", "1 1 0\n"),
        (r#"BEGIN { if (0) a = 1; s = "x"; print (s == a), (a < s), (s > a) }"#, "", "0 1 1\n"),
        // A variable that may hold an array (a call result) is not tracked.
        (r#"BEGIN { r = json_flatten("{bad"); print length(r) }"#, "", "0\n"),
    ];
    for backend_arg in BACKEND_ARGS {
        for (prog, input, expected) in cases {
            Command::cargo_bin("zawk")
                .unwrap()
                .arg(String::from(*backend_arg))
                .arg(prog)
                .write_stdin(input)
                .assert()
                .success()
                .stdout(String::from(expected));
        }
    }
}

#[test]
fn uninit_numeric_map_elem_stays_uninit_after_read() {
    // Reading a missing element of a numeric array creates it, as in awk, but it stays the
    // uninitialized value ("" as a string) until it is assigned.
    let cases = [
        (r#"BEGIN { A[1] = 5; print "[" A[2] "]"; print "[" A[2] "]"; print length(A), (2 in A) }"#, "[]\n[]\n2 1\n"),
        (r#"BEGIN { A[1] = 5; x = A[2]; print "[" A[2] "]"; A[2] = 0; print "[" A[2] "]" }"#, "[]\n[0]\n"),
        (r#"BEGIN { A[1] = 5; print (A[3] == ""), (A[3] == ""); A[3] = 0; print (A[3] == "") }"#, "1 1\n0\n"),
        (r#"BEGIN { A[1] = 5; x = A[2]; delete A[2]; print "[" A[2] "]"; A[2]++; print "[" A[2] "]" }"#, "[]\n[1]\n"),
        (r#"BEGIN { A[1] = 5; x = A[2]; delete A; print "[" A[2] "]"; A[2] += 0; print "[" A[2] "]" }"#, "[]\n[0]\n"),
        (r#"BEGIN { A[1] = 5; b = A[2]; c = A[2]; print "[" b "][" c "]" }"#, "[][]\n"),
        (r#"BEGIN { A[1] = 5; y = A[8] + 1; print typeof(A[8]), "[" A[8] "]"; A[8] = 7; print typeof(A[8]) }"#, "unassigned []\nnumber\n"),
    ];
    for backend_arg in BACKEND_ARGS {
        for (prog, expected) in cases {
            Command::cargo_bin("zawk")
                .unwrap()
                .arg(String::from(*backend_arg))
                .arg(prog)
                .assert()
                .success()
                .stdout(String::from(expected));
        }
    }
}

#[test]
fn printf_numeric_c_pads_by_bytes() {
    // gawk pads a numeric `%c` by its UTF-8 bytes, a string `%c` by its first character.
    let cases: &[(&str, &str)] = &[
        (r#"BEGIN { printf "[%3c]", 233 }"#, "[ é]"),
        (r#"BEGIN { printf "[%-3c]", 233 }"#, "[é ]"),
        (r#"BEGIN { printf "[%5c]", 233 }"#, "[   é]"),
        (r#"BEGIN { printf "[%3c]", 65 }"#, "[  A]"),
        (r#"BEGIN { printf "[%3c]", "é" }"#, "[  é]"),
        (r#"BEGIN { printf "[%3s]", "é" }"#, "[  é]"),
    ];
    for backend_arg in BACKEND_ARGS {
        for (prog, expected) in cases {
            Command::cargo_bin("zawk")
                .unwrap()
                .arg(String::from(*backend_arg))
                .arg(prog)
                .assert()
                .success()
                .stdout(String::from(*expected));
        }
    }
}

#[test]
fn tsv_output_single_empty_field_warns_once() {
    // TSV has no quoting: a one-field row with an empty field can only be an empty line, which
    // reads back as no fields. zawk prints it anyway and warns once per run.
    for backend_arg in BACKEND_ARGS {
        let out = Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .args(["-itsv", "-otsv", r#"{ $1 = ""; NF = 1; print }"#])
            .write_stdin("a\tb\nc\td\n")
            .assert()
            .success()
            .stdout("\n\n")
            .get_output()
            .stderr
            .clone();
        let err = String::from_utf8(out).unwrap();
        assert_eq!(err.matches("single empty field").count(), 1, "{}", err);
        // Non-empty single fields and CSV output do not warn.
        for (fmt, prog, expected) in [
            ("-otsv", r#"{ $1 = "x"; NF = 1; print }"#, "x\n"),
            ("-ocsv", r#"{ $1 = ""; NF = 1; print }"#, "\"\"\n"),
        ] {
            Command::cargo_bin("zawk")
                .unwrap()
                .arg(backend_arg)
                .args(["-itsv", fmt, prog])
                .write_stdin("a\tb\n")
                .assert()
                .success()
                .stdout(expected)
                .stderr("");
        }
    }
}

#[test]
fn csv_output_single_empty_field_is_quoted() {
    // A one-field row whose field is empty is written as `""` (like `to_csv`), not as a bare
    // empty line that reads back as zero fields; several fields need no quoting.
    for backend_arg in BACKEND_ARGS {
        for prog in [r#"{ print $1 }"#, r#"{ $1 = $1; print }"#] {
            Command::cargo_bin("zawk")
                .unwrap()
                .arg(backend_arg)
                .args(["-itsv", "-ocsv", prog])
                .write_stdin("a\n\nx\n")
                .assert()
                .success()
                .stdout("a\n\"\"\nx\n");
        }
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .args(["-itsv", "-ocsv", r#"{ print $1, $1 }"#])
            .write_stdin("a\n\n")
            .assert()
            .success()
            .stdout("a,a\n,\n");
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .args(["-icsv", r#"{ print NR, NF, "[" $1 "]" }"#])
            .write_stdin("a\n\"\"\nx\n")
            .assert()
            .success()
            .stdout("1 1 [a]\n2 1 []\n3 1 [x]\n");
    }
}

// uniq() accepts arrays of numbers (map[int]int, map[int]float) and keeps their value type.
#[test]
fn uniq_numeric_arrays() {
    let cases = [
        (
            "BEGIN { x[1]=3; x[2]=1; x[3]=3; x[4]=10; u=uniq(x); print length(u), u[1], u[2], u[3], u[2]+1 }",
            "3 1 3 10 4\n",
        ),
        (
            "BEGIN { x[1]=3; x[2]=1; x[3]=3; u=uniq(x, \"keep\"); v=uniq(x, \"desc\"); print u[1], u[2], v[1] }",
            "3 1 3\n",
        ),
        (
            "BEGIN { x[1]=2.5; x[2]=0.5; x[3]=2.5; x[4]=-0.0; x[5]=0; u=uniq(x); print length(u), u[1], u[2], u[3] }",
            "3 0 0.5 2.5\n",
        ),
        // Storing strings in the result makes both arrays string arrays.
        (
            "BEGIN { x[1]=1; x[2]=1; u=uniq(x); u[2]=\"z\"; print length(u), u[1], u[2] }",
            "2 1 z\n",
        ),
        ("BEGIN { print length(uniq(x)) }", "0\n"),
    ];
    for backend_arg in BACKEND_ARGS {
        for (prog, expected) in cases {
            Command::cargo_bin("zawk")
                .unwrap()
                .arg(backend_arg)
                .arg(prog)
                .assert()
                .success()
                .stdout(expected);
        }
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .arg("{ a[NR] = $1 + 0 } END { u = uniq(a); print length(u), u[1], u[3] }")
            .write_stdin("3\n1\n3\n2\n")
            .assert()
            .success()
            .stdout("3 1 3\n");
    }
}

// The array statistics skip empty values (as SQL aggregates skip NULL); _quantile warns on a
// q outside [0, 1].
#[test]
fn array_stats_skip_empty_values() {
    let prog = r#"BEGIN { a[1]=3; a[2]=1; a[3]="x"; a[4]=""; a[5]=10
  print _min(a), _max(a), _sum(a), _mean(a), _median(a), _mode(a), _argmin(a), _argmax(a)
  e[1]=""; print _min(e), _mean(e), "[" _argmin(e) "]" }"#;
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .arg(prog)
            .assert()
            .success()
            .stdout("0 10 14 3.5 2 0 3 5\n0 0 []\n");
        let out = Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .arg(r#"BEGIN { a[1]=1; a[2]=3; print _quantile(a, 2), ERRNO != "" }"#)
            .assert()
            .success()
            .stdout("3 1\n")
            .get_output()
            .stderr
            .clone();
        let err = String::from_utf8_lossy(&out);
        assert!(err.contains("_quantile: q 2 is not between 0 and 1"), "{err}");
    }
}

// grok: named captures of the default pattern library, a `:type` suffix only names the key,
// captures that did not participate are left out, custom definitions in the Logstash patterns
// file format, and a warning (ERRNO) for an unknown pattern or a bad definition.
#[test]
fn grok_named_captures() {
    let prog = r##"BEGIN {
  m = grok("GET /index.html 200", "%{WORD:method} %{URIPATHPARAM:path} %{NUMBER:status:int}")
  print m["method"], m["path"], m["status"] + 1, length(m)
  m = grok("ab", "%{WORD:w}(?:-%{INT:i})?"); print m["w"], ("i" in m)
  print length(grok("abc", "%{NUMBER:n}"))
  s = "call 138-0013-8000 or a.b@example.com"
  e = grok(s, "%{EMAILADDRESS:email}")
  p = grok(s, "%{PHONE:phone}", "# phone numbers\nPHONE \\+?[0-9][0-9-]{6,15}")
  print e["email"], p["phone"]
  m = grok("127.0.0.1 - frank [10/Oct/2000:13:55:36 -0700] \"GET /a.gif HTTP/1.0\" 200 2326", "%{COMMONAPACHELOG}")
  print m["clientip"], m["auth"], m["verb"], m["response"], m["bytes"]
  for (i = 0; i < 3; i++) n += length(grok("x", "%{NOPE:n}"))
  print n, (ERRNO ~ /unknown pattern %\{NOPE\}/)
  print length(grok("x", "%{WORD:a}", "BAD")), (ERRNO ~ /invalid definition/)
  grok("x", "(%{NOPE"); print ERRNO
  grok("x", "%{WORD:a}(["); print ERRNO
  grok("x", "%{WORD:a}\\p{Nope}"); print ERRNO
}"##;
    for backend_arg in BACKEND_ARGS {
        let out = Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .arg(prog)
            .assert()
            .success()
            .stdout(
                "GET /index.html 201 3\nab 0\n0\na.b@example.com 138-0013-8000\n\
                 127.0.0.1 frank GET 200 2326\n0 1\n0 1\n\
                 grok: invalid pattern \"(%{NOPE\": unclosed %{...}, empty %{} or more than 3 parts \
                 (expected %{NAME}, %{NAME:key} or %{NAME:key:type})\n\
                 grok: invalid pattern \"%{WORD:a}([\": invalid regex: invalid character class\n\
                 grok: invalid pattern \"%{WORD:a}\\\\p{Nope}\": invalid regex: unicode property not found\n",
            )
            .get_output()
            .stderr
            .clone();
        let err = String::from_utf8_lossy(&out);
        // the warning is printed once, not for every call
        assert_eq!(err.matches("unknown pattern %{NOPE}").count(), 1, "{err}");
    }
    let out = Command::cargo_bin("zawk")
        .unwrap()
        .arg(r#"BEGIN { m = grok("x") }"#)
        .output()
        .unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("expects 2 or 3 arguments"), "{err}");
}

#[test]
fn grok_input() {
    // --grok splits each line by the named captures, in pattern order, FI maps them, $0 is the
    // line, and lines that do not match are skipped.
    let input = "10.0.0.1 GET /index.html 200 512\ngarbage\r\n10.0.0.2 POST /login 401 64\r\n";
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .args(["--grok", "%{IP:client} %{WORD:method} %{NOTSPACE:path} %{NUMBER:status} %{NUMBER:bytes:int}"])
            .arg(r#"{ s += $FI["bytes"]; print NR, NF, $FI["client"], $2, "[" $0 "]" } END { print s, FI["path"] }"#)
            .write_stdin(input)
            .assert()
            .success()
            .stdout(
                "1 5 10.0.0.1 GET [10.0.0.1 GET /index.html 200 512]\n\
                 2 5 10.0.0.2 POST [10.0.0.2 POST /login 401 64]\n576 3\n",
            );
    }
}

#[test]
fn grok_jsonl_crlf_non_ascii_drops_cr() {
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .args(["--grok", "%{GREEDYDATA:x}"])
            .arg(r#"{ print "[" $0 "]", "[" $1 "]" }"#)
            .write_stdin("café\r\n")
            .assert()
            .success()
            .stdout("[café] [café]\n");

        Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .arg("-ijsonl")
            .arg(r#"{ print "[" $0 "]", "[" $1 "]" }"#)
            .write_stdin("\"café\"\r\n")
            .assert()
            .success()
            .stdout("[\"café\"] [café]\n");
    }
}

#[test]
fn grok_input_with_definitions() {
    let dir = tempdir().unwrap();
    let defs = dir.path().join("my.grok");
    std::fs::write(
        &defs,
        "# custom patterns\nREQ %{WORD:method} %{NOTSPACE:path}\n\nLINE %{IP:client} %{REQ} %{NUMBER:status}\n",
    )
    .unwrap();
    for backend_arg in BACKEND_ARGS {
        Command::cargo_bin("zawk")
            .unwrap()
            .arg(backend_arg)
            .args(["--grok", "%{LINE}", "--grok-defs"])
            .arg(&defs)
            .arg(r#"{ print $1, $2, $3, $FI["status"] }"#)
            .write_stdin("10.0.0.1 GET /a 200\nnope\n")
            .assert()
            .success()
            .stdout("10.0.0.1 GET /a 200\n");
    }
}

#[test]
fn grok_input_errors() {
    for (args, msg) in [
        (vec!["--grok", "%{NOPE:x}"], "unknown pattern %{NOPE}"),
        (vec!["--grok", "%{IP}"], "no named captures"),
        (vec!["--grok", "%{IP:x}", "--grok-defs", "/no/such/file"], "cannot read --grok-defs"),
    ] {
        let out = Command::cargo_bin("zawk")
            .unwrap()
            .args(args)
            .arg("{ print }")
            .write_stdin("1.2.3.4\n")
            .output()
            .unwrap();
        assert!(!out.status.success());
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains(msg), "{err}");
    }
}

// `getline "x"` reads into the string constant (getline is not an operand of concatenation): the
// error says so and suggests `(getline) "x"`, rather than reporting a confusing assignment.
#[test]
fn getline_into_constant_explains_concatenation() {
    for prog in [r#"NR==1{print getline "x"}"#, r#"NR==1{x = getline 1}"#] {
        let out = Command::cargo_bin("zawk")
            .unwrap()
            .arg(prog)
            .write_stdin("a\nb\n")
            .assert()
            .failure()
            .get_output()
            .stderr
            .clone();
        let err = String::from_utf8(out).unwrap();
        assert!(err.contains("`getline` cannot read into"), "{}", err);
        assert!(err.contains("write `(getline) ...`"), "{}", err);
        assert!(!err.contains("cannot assign to"), "{}", err);
    }
    Command::cargo_bin("zawk")
        .unwrap()
        .arg(r#"NR==1{print (getline) "x"}"#)
        .write_stdin("a\nb\n")
        .assert()
        .success()
        .stdout("1x\n");
}
