//! Some utility functions for running AWK programs from Rust code. It is primarily used to test
//! "everything but main" end to end; there's a test suite at the end.
#[cfg(feature = "unstable")]
use crate::bytecode::Interp;
use crate::{
    arena::Arena,
    ast,
    cfg::{self, Escaper},
    codegen::{self, intrinsics::IntoRuntime},
    common::{ExecutionStrategy, Result},
    compile, lexer,
    parsing::syntax,
    pushdown::FieldSet,
    runtime::{
        self, ChainedReader,
        splitter::{
            batch::{ByteReader, CSVReader, InputFormat},
            regex::RegexSplitter,
        },
        writers::testing::FakeFs,
    },
    types::{self, get_types},
};

use hashbrown::HashMap;
use std::io::{self, Write};
use std::iter::FromIterator;

const FILE_BREAK: &str = "<<<FILE BREAK>>>";

fn split_stdin(
    stdin: String,
) -> impl Iterator<Item = (Box<dyn io::Read + Send>, String)> + 'static {
    Vec::from_iter(
        stdin
            .split(FILE_BREAK)
            .map(String::from)
            .enumerate()
            .map(|(i, x)| {
                let reader: Box<dyn io::Read + Send> = Box::new(std::io::Cursor::new(x));
                (reader, format!("fake_stdin_{}", i))
            }),
    )
    .into_iter()
}
macro_rules! with_reader {
    ($report:expr, $inp:expr, |$id:ident| $body:expr) => {
        match $report {
            cfg::SepAssign::Unsure => {
                let $id = simulate_stdin_regex($inp);
                $body
            }
            cfg::SepAssign::Potential {
                field_sep,
                record_sep,
            } => {
                // TODO: unify this code with the code in main.
                let field_sep = field_sep.unwrap_or(b" ");
                let record_sep = record_sep.unwrap_or(b"\n");
                if field_sep.len() == 1 && record_sep.len() == 1 {
                    if field_sep == b" " && record_sep == b"\n" {
                        let $id = simulate_stdin_whitespace($inp);
                        $body
                    } else {
                        let $id = simulate_stdin_singlechar(field_sep[0], record_sep[0], $inp);
                        $body
                    }
                } else {
                    let $id = simulate_stdin_regex($inp);
                    $body
                }
            }
        }
    };
}

fn simulate_stdin_singlechar(
    field_sep: u8,
    record_sep: u8,
    inp: impl Into<String>,
) -> impl IntoRuntime + runtime::LineReader {
    ByteReader::new(
        split_stdin(inp.into()),
        field_sep,
        record_sep,
        runtime::CHUNK_SIZE,
        /*check_utf8=*/ true,
        ExecutionStrategy::Serial,
        Default::default(),
    )
}

fn simulate_stdin_whitespace(inp: impl Into<String>) -> impl IntoRuntime + runtime::LineReader {
    ByteReader::new_whitespace(
        split_stdin(inp.into()),
        runtime::CHUNK_SIZE,
        /*check_utf8=*/ true,
        ExecutionStrategy::Serial,
        Default::default(),
    )
}

fn simulate_stdin<LR: runtime::LineReader>(
    inp: impl Into<String>,
    mut f: impl FnMut(Box<dyn io::Read + Send>, String) -> LR,
) -> ChainedReader<LR>
where
    ChainedReader<LR>: IntoRuntime,
{
    ChainedReader::new(split_stdin(inp.into()).map(|(r, name)| f(r, name)))
}

fn simulate_stdin_csv(
    ifmt: InputFormat,
    inp: impl Into<String>,
    strat: ExecutionStrategy,
) -> impl IntoRuntime + runtime::LineReader {
    CSVReader::new(
        split_stdin(inp.into()),
        ifmt,
        runtime::CHUNK_SIZE,
        /*check_utf8=*/ true,
        strat,
        Default::default(),
    )
}

fn simulate_stdin_regex(inp: impl Into<String>) -> impl IntoRuntime + runtime::LineReader {
    simulate_stdin(inp, |reader, name| {
        RegexSplitter::new(
            reader,
            runtime::CHUNK_SIZE,
            name,
            /*check_utf8=*/ false,
        )
    })
}

const _PRINT_DEBUG_INFO: bool = false;

type Prog<'a> = &'a ast::Prog<'a, 'a, &'a str>;

type ProgResult<'a> = Result<(
    String,                        /* output */
    String,                        /* debug info */
    HashMap<&'a str, compile::Ty>, /* type info */
)>;

const CODEGEN_CONFIG: codegen::Config = codegen::Config {
    opt_level: 0,
    num_workers: 1,
};

pub(crate) fn run_program<'a>(
    a: &'a Arena,
    prog: &str,
    stdin: impl Into<String>,
    esc: Escaper,
    ifmt: Option<InputFormat>,
    strat: ExecutionStrategy,
) -> ProgResult<'a> {
    let stmt = parse_program(prog, a, esc, strat)?;
    run_prog(a, stmt, stdin, esc, ifmt, strat)
}

pub(crate) fn run_cranelift(
    prog: &str,
    stdin: impl Into<String>,
    esc: Escaper,
    ifmt: Option<InputFormat>,
    strat: ExecutionStrategy,
) -> Result<String> {
    let a = Arena::default();
    let stmt = parse_program(prog, &a, esc, strat)?;
    let mut ctx = cfg::ProgramContext::from_prog(&a, stmt, esc)?;
    ctx.fold_regex_constants = true;
    let sep_analysis = ctx.analyze_sep_assignments();
    if _PRINT_DEBUG_INFO {
        let mut buf = Vec::<u8>::new();
        ctx.dbg_print(&mut buf).unwrap();
        eprintln!("{}", String::from_utf8(buf).unwrap());
    }
    let fake_fs = FakeFs::default();
    if let Some(ifmt) = ifmt {
        compile::run_cranelift(
            &mut ctx,
            simulate_stdin_csv(ifmt, stdin, strat),
            fake_fs.clone(),
            codegen::Config {
                opt_level: CODEGEN_CONFIG.opt_level,
                num_workers: strat.num_workers(),
            },
            Default::default(),
        )?;
    } else {
        with_reader!(sep_analysis, stdin, |reader| {
            compile::run_cranelift(
                &mut ctx,
                reader,
                fake_fs.clone(),
                CODEGEN_CONFIG,
                Default::default(),
            )?;
        });
    }
    let v = fake_fs.stdout.read_data();
    match String::from_utf8(v) {
        Ok(s) => Ok(s),
        Err(e) => err!("program produced invalid unicode: {}", e),
    }
}

#[cfg(feature = "unstable")]
pub(crate) fn bench_program(
    prog: &str,
    stdin: impl Into<String>,
    esc: Escaper,
    strat: ExecutionStrategy,
) -> Result<String> {
    let a = Arena::default();
    let stmt = parse_program(prog, &a, esc, strat)?;
    let (mut interp, stdout) = compile_program(&a, stmt, stdin, esc, strat)?;
    run_prog_nodebug(&mut interp, stdout)
}

pub(crate) fn used_fields(prog: &str) -> Result<FieldSet> {
    let a = Arena::default();
    let esc = Escaper::Identity;
    let stmt = parse_program(prog, &a, esc, ExecutionStrategy::Serial)?;
    let mut ctx = cfg::ProgramContext::from_prog(&a, stmt, esc)?;
    compile::used_fields(&mut ctx)
}

pub(crate) fn parse_program<'a>(
    prog: &str,
    a: &'a Arena,
    esc: Escaper,
    strat: ExecutionStrategy,
) -> Result<Prog<'a>> {
    let prog = a.alloc_str(prog);
    let lexer = lexer::Tokenizer::new(prog);
    let mut buf = Vec::new();
    let mut program = ast::Prog::from_stage(a, strat.stage());
    let parser = syntax::ProgParser::new();
    match parser.parse(a, &mut buf, &mut program, lexer) {
        Ok(()) => {
            match esc {
                Escaper::CSV => program.output_sep = Some(b","),
                Escaper::TSV => program.output_sep = Some(b"\t"),
                Escaper::Identity => {}
            };
            Ok(a.alloc(program))
        }
        Err(e) => {
            let mut ix = 0;
            let mut msg: String = "failed to parse program:\n======\n".into();
            for line in prog.lines() {
                msg.push_str(format!("[{:3}] {}\n", ix, line).as_str());
                ix += line.len() + 1;
            }
            err!("{}=====\nError: {:?}", msg, e)
        }
    }
}

#[cfg(feature = "unstable")]
fn compile_program<'a>(
    a: &'a Arena,
    prog: Prog<'a>,
    stdin: impl Into<String>,
    esc: Escaper,
    strat: ExecutionStrategy,
) -> Result<(Interp<'a, impl runtime::LineReader>, FakeFs)> {
    let mut ctx = cfg::ProgramContext::from_prog(a, prog, esc)?;
    let fake_fs = FakeFs::default();
    Ok((
        compile::bytecode(
            &mut ctx,
            simulate_stdin_regex(stdin),
            fake_fs.clone(),
            strat.num_workers(),
        )?,
        fake_fs,
    ))
}

#[cfg(feature = "unstable")]
fn run_prog_nodebug<LR: runtime::LineReader>(
    interp: &mut Interp<LR>,
    fake_fs: FakeFs,
) -> Result<String /*output*/> {
    interp.run()?;
    let v = fake_fs.stdout.read_data();
    match String::from_utf8(v) {
        Ok(s) => Ok(s),
        Err(e) => err!("program produced invalid unicode: {}", e),
    }
}

pub(crate) fn run_prog<'a>(
    arena: &'a Arena,
    prog: Prog<'a>,
    stdin: impl Into<String>,
    esc: Escaper,
    ifmt: Option<InputFormat>,
    strat: ExecutionStrategy,
) -> ProgResult<'a> {
    let mut ctx = cfg::ProgramContext::from_prog(arena, prog, esc)?;
    // NB the invert_ident machinery only works for global identifiers. We could get it to work in
    // a limited capacity for locals, but it would require a lot more bookkeeping.
    let ident_map = ctx._invert_ident();
    let fake_fs = FakeFs::default();
    let (instrs, type_map) = {
        let mut instrs_buf = Vec::<u8>::new();
        writeln!(&mut instrs_buf, "\nCFG:").unwrap();
        ctx.dbg_print(&mut instrs_buf).unwrap();
        writeln!(&mut instrs_buf).unwrap();
        let types::TypeInfo { var_tys, func_tys } = get_types(&ctx)?;
        // ident_map : Ident -> &str (but only has globals)
        // ts: Ident -> Type
        //
        // We want the types of all the entries in ts that show up in ident_map.
        let type_map: HashMap<&'a str, compile::Ty> = var_tys
            .iter()
            .flat_map(|((ident, _, _), ty)| ident_map.get(&ident._base()).map(|s| (*s, *ty)))
            .collect();
        macro_rules! with_interp {
            ($interp:ident, $body: expr) => {
                if let Some(ifmt) = ifmt {
                    let mut $interp = compile::bytecode(
                        &mut ctx,
                        simulate_stdin_csv(ifmt, stdin, strat),
                        fake_fs.clone(),
                        strat.num_workers(),
                    )?;
                    $body
                } else {
                    let mut $interp = compile::bytecode(
                        &mut ctx,
                        simulate_stdin_regex(stdin),
                        fake_fs.clone(),
                        strat.num_workers(),
                    )?;
                    $body
                }
            };
        }
        with_interp!(interp, {
            for (i, func) in interp.instrs().iter().enumerate() {
                writeln!(&mut instrs_buf, "function {} {{", i).unwrap();
                for (j, inst) in func.iter().enumerate() {
                    writeln!(&mut instrs_buf, "\t[{:2}] {:?}", j, inst).unwrap();
                }
                writeln!(&mut instrs_buf, "}}").unwrap();
            }
            let instrs = String::from_utf8(instrs_buf).unwrap();
            if _PRINT_DEBUG_INFO {
                eprintln!(
                    "func_tys={:?}\nvar_tys={:?}\n=========\n",
                    func_tys, var_tys
                );
                eprintln!("{}", instrs);
            }
            interp.run()?;
            (instrs, type_map)
        })
    };

    let v = fake_fs.stdout.read_data();
    match String::from_utf8(v) {
        Ok(s) => Ok((s, instrs, type_map)),
        Err(e) => err!("program produced invalid UTF-8: {}", e),
    }
}

mod tests {
    use super::*;

    macro_rules! test_program_parallel {
        ($desc:ident, $strat:tt, $e:expr, $in:expr, $out:expr) => {
            mod $desc {
                use super::*;

                #[test]
                fn bytecode() {
                    let a = Arena::default();
                    let out = run_program(
                        &a,
                        $e,
                        $in,
                        Escaper::Identity,
                        Some(InputFormat::CSV),
                        ExecutionStrategy::$strat,
                    );
                    match out {
                        Ok((out, instrs, ts)) => {
                            let expected = $out;
                            assert_eq!(out, expected, "{}\nTypes:\n{:?}", instrs, ts);
                        }
                        Err(e) => panic!("failed to run program: {}", e),
                    }
                }
            }
        };
    }

    // TODO our unprincipled way of parsing arguments for this macro is making it pretty unwieldy.
    macro_rules! test_program {
        ($desc:ident, $e:expr, $out:expr) => {
            test_program!($desc, $e, $out, @input "", @types [], @out_fmt Escaper::Identity, @csv None);
        };
        ($desc:ident, $e:expr, $out:expr, @out_fmt $esc:expr) => {
            test_program!($desc, $e, $out, @input "", @types [], @out_fmt $esc, @csv None);
        };
        ($desc:ident, $e:expr, $out:expr, @csv $csv:expr) => {
            test_program!($desc, $e, $out, @input "", @types [], @out_fmt Escaper::Identity, @csv $csv);
        };
        ($desc:ident, $e:expr, $out:expr, @input $inp:expr) => {
            test_program!($desc, $e, $out, @input $inp, @types [], @out_fmt Escaper::Identity, @csv None);
        };
        ($desc:ident, $e:expr, $out:expr, @input $inp:expr, @csv $csv:expr) => {
            test_program!($desc, $e, $out, @input $inp, @types [], @out_fmt Escaper::Identity, @csv $csv);
        };
        ($desc:ident, $e:expr, $out:expr, @input $inp:expr,
         @types [ $($i:ident :: $ty:expr),* ]) => {
            test_program!($desc, $e, $out, @input $inp, @types [$($i :: $ty),*], @out_fmt Escaper::Identity, @csv None);
        };
        ($desc:ident, $e:expr, $out:expr, @input $inp:expr,
         @types [ $($i:ident :: $ty:expr),* ], @out_fmt $esc:expr, @csv $csv:expr) => {
            mod $desc {
                use super::*;
                #[test]
                fn bytecode() {
                    let a = Arena::default();
                    let out = run_program(&a, $e, $inp, $esc, $csv, ExecutionStrategy::Serial);
                    match out {
                        Ok((out, instrs, ts)) => {
                            let expected = $out;
                            assert_eq!(out, expected, "{}\nTypes:\n{:?}", instrs, ts);
                            {
                                #[allow(unused)]
                                use crate::compile::Ty::*;
                                $(
                                    assert_eq!(
                                      ts.get(stringify!($i)).cloned(),
                                      Some($ty),
                                      "Expected identifier {} to have type {:?}. Types: {:?}\n{}\n",
                                      stringify!($i), $ty, ts, instrs,
                                    );
                                 )*
                            }
                        }
                        Err(e) => panic!("failed to run program: {}", e),
                    }
                }

                #[test]
                fn cranelift() {
                    match run_cranelift($e, $inp, $esc, $csv, ExecutionStrategy::Serial) {
                        Ok(out) => assert_eq!(out, $out),
                        Err(e) => panic!("{}", e),
                    }
                }
            }
        };
    }

    macro_rules! test_program_csv {
        ($desc:ident, $e:expr, $out:expr, @input $inp:expr) => {
            test_program!(
                $desc, $e, $out, @input $inp,
                @types [], @out_fmt Escaper::Identity, @csv Some(InputFormat::CSV)
            );
        };
    }

    macro_rules! test_program_tsv {
        ($desc:ident, $e:expr, $out:expr, @input $inp:expr) => {
            test_program!(
                $desc, $e, $out, @input $inp,
                @types [], @out_fmt Escaper::Identity, @csv Some(InputFormat::TSV)
            );
        };
    }

    // TODO: extend testing macros to read non-stdout files and test more of those cases.

    #[test]
    fn basic_used_fields() {
        let p1 = r#"{ print $0; x=1; if (z) { x=3 } else { x=4 }; print $x, $5; }"#;
        let mut s1 = FieldSet::singleton(0);
        s1.set(3);
        s1.set(4);
        s1.set(5);
        assert_eq!(s1, used_fields(p1).unwrap());

        let p2 = r#"{ for (i=1; i<=NF; i++) { print $i; }; }"#;
        assert_eq!(FieldSet::all(), used_fields(p2).unwrap());
    }

    #[test]
    fn used_fields_with_joins() {
        let p1 = r#"{ print $0; x=1; if (z) { x=3 } else { x=4 }; print join_fields(x, 8); }"#;
        let mut s1 = FieldSet::singleton(0);
        s1.set(3);
        s1.set(4);
        s1.set(5);
        s1.set(6);
        s1.set(7);
        s1.set(8);
        assert_eq!(s1, used_fields(p1).unwrap());
    }

    #[test]
    fn used_fields_maps() {
        let p1 = r#"{ m[1]=1; m[2]=3; y=m[8]; for (i in m) print $i; }"#;
        let mut s1 = FieldSet::singleton(1);
        s1.set(2);
        s1.set(8);
        assert_eq!(s1, used_fields(p1).unwrap());

        let p2 = r#"{ m[1]=1; m[2]=3; y=m[8]; for (i in m) print $m[i]; }"#;
        let mut s2 = FieldSet::singleton(1);
        s2.set(3);
        s2.set(0);
        assert_eq!(s2, used_fields(p2).unwrap());

        let p3 = r#"{ m[1]=1; m[2]=3; print $m[$2]; }"#;
        s2.set(2);
        assert_eq!(s2, used_fields(p3).unwrap());
    }

    #[test]
    fn used_fields_functions() {
        // We handle functions pretty imprecisely at the moment, but basic stuff does work.

        let p1 = r#"function one() { return 1; } { print $one(); }"#;
        let s1 = FieldSet::singleton(1);
        assert_eq!(s1, used_fields(p1).unwrap());

        // Arguments flow into the parameters, arrays both ways.
        let p2 = r#"function f(i) { return $i } { print f(3) }"#;
        assert_eq!(FieldSet::singleton(3), used_fields(p2).unwrap());
        let p3 = r#"function g(a) { return $a[1] } { m[1] = 2; print g(m) }"#;
        assert!(used_fields(p3).unwrap().get(2));
        let p4 = r#"function h(a) { a[1] = 4 } { h(m); print $m[1] }"#;
        assert!(used_fields(p4).unwrap().get(4));
    }

    #[test]
    fn used_fields_global_variable_store_poisons() {
        // frawk used to get this one wrong and build a used-field set of {2}.
        let p1 = r#"function unused() { print x; } { x=2; x=NF; print $x; }"#;
        let s1 = FieldSet::all();
        assert_eq!(s1, used_fields(p1).unwrap());
    }

    test_program_parallel!(
        parallel_aggs,
        ShardPerFile,
        r#"BEGIN { y="hello"; }
        { x += $1; y= y " there"; m[1]++; p=PID;}
        PREPARE {
            if (y == "hello") {
                y = "hello there";
            }
            if (PID == 1) {
                print "worker done";
            }
        }
        END {
            print x, y, m[1], length(m), (p>0);
        }"#,
        r#"1,2<<<FILE BREAK>>>3,4<<<FILE BREAK>>>5,6<<<FILE BREAK>>>7,8
9,10"#,
        "worker done\n25 hello there 5 1 1\n"
    );

    test_program_parallel!(
        header_first,
        ShardPerFile,
        r#"BEGIN { getline; print $1,$2; }
        { x += $1;}
        END { print x; }"#,
        r#"1,2<<<FILE BREAK>>>3,4<<<FILE BREAK>>>5,6<<<FILE BREAK>>>7,8
9,10"#,
        "1 2\n24\n"
    );

    test_program!(
        map_default_args,
        r#"
        function unused() { return 72; }
       function ap(n,  m) {
       m[n] = n + 1;
       for (k in m) {
        print k, m[k]
       }
       }
       BEGIN{ ap(0, m); ap(1); ap(2); ap(3); }"#,
        "0 1\n1 2\n2 3\n3 4\n"
    );

    test_program!(
        print_concat_pieces,
        r#"BEGIN { OFMT="%.2f"; CONVFMT="%.3f"; x = 3.14159; print x, x "", "a" x "b" 1e3 u, x;
                   s = "0123456789abcdef"; print s ":" s ":" 7 }
           { print $1 ":" ($1 = "z") ":" $1, $0 }"#,
        "3.14 3.142 a3.142b1000 3.14\n0123456789abcdef:0123456789abcdef:7\nx:z:z z y\n",
        @input "x y"
    );

    test_program!(
        map_join_points_1,
        r#"BEGIN { if (1) { m1[1]=3; y=m1; } else { m2[2]=5; y=m2}; print y[1], y[2]; }"#,
        "3 0\n"
    );

    test_program!(
        map_join_points_2,
        r#"{ if ($1) { y=ARGV; print y[1];} }"#,
        ""
    );

    test_program!(
        rand_basics,
        r#" BEGIN {
        srand(1234);
        seed1 = srand(1234);
        x1 = rand(); y1 = rand(); z1 = rand();
        seed2 = srand(1234);
        x2 = rand(); y2 = rand(); z2 = rand();
        print (seed1 == seed2), (x1 == x2), (y1 == y2), (z1 == z2);
        }"#,
        "1 1 1 1\n"
    );

    test_program!(
        basic_csv_render,
        r#"BEGIN { print "hi", "there"; print "comma,\"in field","and a\ttab"; }"#,
        // RFC 4180: a tab does not need quotes, quotes are doubled.
        "hi,there\n\"comma,\"\"in field\",and a\ttab\n",
        @out_fmt Escaper::CSV
    );

    test_program!(
        basic_tsv_render,
        r#"BEGIN { print "hi", "there"; print "comma,\"in field","and a\ttab"; }"#,
        "hi\tthere\ncomma,\"in field\tand a\\ttab\n",
        @out_fmt Escaper::TSV
    );

    test_program!(
        basic_multi_file,
        // test some OFS/ORS behavior for good measure
        r#"BEGIN { OFS="  "; ORS="~\n"} { print "["FILENAME,NR,FNR"]", $0; }"#,
          r#"[fake_stdin_0  1  1]  this is~
[fake_stdin_0  2  2]  the first file~
[fake_stdin_1  3  1]  And this~
[fake_stdin_1  4  2]  is the second file~
[fake_stdin_1  5  3]  it has one more line~
"#,
          @input r#"this is
the first file<<<FILE BREAK>>>And this
is the second file
it has one more line"#
    );

    test_program!(
        break_in_begin,
        r#" BEGIN { while(1) { i++; if (i > 6) break; } print i }"#,
        "7\n"
    );

    test_program!(
        basic_next,
        r#"{
        if ((NR%2) == 0) { next; };
        print "["FILENAME,NR,FNR"]", $0;}"#,
          r#"[fake_stdin_0 1 1] this is
[fake_stdin_1 3 1] And this
[fake_stdin_1 5 3] it has one more line
"#,
          @input r#"this is
the first file<<<FILE BREAK>>>And this
is the second file
it has one more line"#
    );
    test_program!(
        basic_next_file,
        r#"
        NR == 1 { nextfile; }
        { print "["FILENAME,NR,FNR"]", $0;}"#,
          r#"[fake_stdin_1 2 1] And this
[fake_stdin_1 3 2] is the second file
[fake_stdin_1 4 3] it has one more line
"#,
          @input r#"this is
the first file<<<FILE BREAK>>>And this
is the second file
it has one more line"#
    );

    test_program_csv!(
        csv_no_escaping,
        r#"function max_of(x, y) { return x<y?y:x; }
        { m=max_of($2+0, m); }
        END { print m; }"#,
          "3\n",
          @input "help,1\nsomeone,2\nout,3\n"
    );

    test_program_csv!(
        csv_no_escaping_partial,
        r#"function max_of(x, y) { return x<(y+0)?y:x; }
        { m=max_of($2, m);}
        END { print m; }"#,
          "3.5\n",
          @input "help,1\nsomeone,2\nout,3.5"
    );
    test_program_csv!(
        csv_quote_escape,
        r#"{ print $2; }"#,
          // Backslashes are plain data in CSV; only "" is an escape.
          "1,2\\t,3\"4\n",
          @input r#"help,"1,2\t,3""4",5"#
    );
    test_program_tsv!(
        tsv_escaping,
        r#"{ print $1,$2,$3; }"#,
        "1 2 3\n1\t23 4 5\n\t6\n",
        @input "1\t2\t3\n1\\t23\t4\t5\\n\\t6\n"
    );

    test_program!(
        tsv_join,
        r#"{ print join_tsv(2, 5);}"#,
        "2,b\t3,c\t4,d\t5,e\n",
        @input "1,a 2,b 3,c 4,d 5,e"
    );

    test_program!(
        csv_join,
        r#"{ print join_csv(2, 5);}"#,
        concat!(r#""2,b","3,c","4,d","5,e""#, "\n"),
        @input "1,a 2,b 3,c 4,d 5,e"
    );

    // `print` and `print $0` write one CSV row: the record as read until a field is assigned,
    // then each field escaped (even after `$0` was rebuilt by reading it).
    test_program!(
        csv_print_record_after_assign,
        r#"{ print; print $0; $1 = "X,\"Y"; print; x = $0; print $0; NF = 3; print }"#,
        concat!(
            r#""a",b"#, "\n", r#""a",b"#, "\n",
            r#""X,""Y",b"#, "\n", r#""X,""Y",b"#, "\n", r#""X,""Y",b,"#, "\n"
        ),
        @input r#""a",b"#, @types [], @out_fmt Escaper::CSV, @csv Some(InputFormat::CSV)
    );

    test_program!(
        tsv_print_record_after_assign,
        r#"{ $1 = "X\tY"; print; print $0; $0 = "p,q"; print }"#,
        "X\\tY\tb\nX\\tY\tb\np\tq\n",
        @input "a,b", @types [], @out_fmt Escaper::TSV, @csv Some(InputFormat::CSV)
    );

    // A CSV record printed as TSV (the format of `-o jsonl/md/table/parquet`) is split into its
    // fields, not written as a single column.
    test_program!(
        csv_record_as_tsv_row,
        r#"{ print; print $0 }"#,
        "a b\tc\\nd\na b\tc\\nd\n",
        @input "\"a b\",\"c\nd\"", @types [], @out_fmt Escaper::TSV, @csv Some(InputFormat::CSV)
    );

    // Whitespace-split text printed as CSV: one column per field.
    test_program!(
        text_record_as_csv_row,
        r#"{ print }"#,
        "a,\"b,c\"\n",
        @input "a  b,c", @types [], @out_fmt Escaper::CSV, @csv None
    );

    test_program!(
        raw_getline,
        r#"{ print "even", $0; getline; print "odd", $0; }"#,
        "even 0\nodd 1\neven 2\nodd 3\n",
        @input "0\n1\n2\n3"
    );

    test_program!(single_stmt, r#"BEGIN {print "hello"}"#, "hello\n");
    test_program!(
        to_lower_upper,
        r#"BEGIN { print tolower("Hi1 there"), toupper("hI there"), tolower(tolower("hi there")); }"#,
        "hi1 there HI THERE hi there\n"
    );
    test_program!(
        factorial,
        r#"BEGIN {
    fact=1
    for (i=1; i<7; i++) {
      fact *= i
    }
    print fact
}"#,
        "720\n"
    );
    test_program!(
        factorial_read_line,
        r#"{
target=$1
fact=1
for (i=1; i<=target; ++i) fact *= i
print fact
}"#,
        "24\n120\n",
        @input "4\n5\n"
    );

    test_program!(
        summorial_while,
        r#"BEGIN {
do {
    i++;
    j += i;
} while( i <= -1)
print i, j;
while (w <= 6) {
z += w++;
}
print w,z;
}"#,
        "1 1\n7 21\n"
    );

    test_program!(
        print_no_space,
        r#"{print}"#,
        "test\n",
        @input "test\n"
    );

    test_program!(
        uncalled_function,
        r#"function unused() { return 5; }
        BEGIN { print "x"; }"#,
        "x\n"
    );

    test_program!(
        join_fields,
        r#"BEGIN{OFS="!";} { print join_fields(1, 3); print join_fields(2, 200, "~"); }"#,
        "1!2!3\n2~3~4~5~6\n",
        @input "1 2 3 4 5 6"
    );

    test_program!(
        map_ops_simple,
        r#"BEGIN {
        for (i=0; i<10; ++i) m[i]=2*i;
        for (i=0; i<10; ++i) {
            res = res OFS m[i]
        }
        print res
}"#,
        " 0 2 4 6 8 10 12 14 16 18\n"
    );

    test_program!(
        recursive_array_func,
        r#"
BEGIN {
    f()
}
            
function f(depth, a, k) {
    ++n
    a[n] = 100-n
    if (depth < 3) {
        f(depth+1)
    }
    for (k in a) {
        printf "depth %d: k=%d v=%d\n", depth, k, a[k]
    }
}"#,
        r#"depth 3: k=4 v=96
depth 2: k=3 v=97
depth 1: k=2 v=98
depth 0: k=1 v=99
"#
    );

    test_program!(
        map_ops,
        r#"BEGIN {
        for (i=0; i<10; ++i) m[i]=2*i;
        for (i in m)
            m[i]++
        for (i=0; i<10; ++i) {
            if (res) {
                res = res OFS m[i]
            } else {
                res = m[i]
            }
        }
        print res
}"#,
        "1 3 5 7 9 11 13 15 17 19\n"
    );

    test_program!(
        basic_regex,
        r#"BEGIN {
        if (!0) print "not!";
        if ("hi" ~ /h./) print "yes1"
        if ("hi" ~ "h.") print "yes2"
        if ("no" ~ /h./) { } else print "no1"
        if ("no" !~ /h./) print "yes3"
        if ("no" !~ /n./) print "no2"
        if ("0123" ~ /\d+/) print "yes4"

}"#,
        "not!\nyes1\nyes2\nno1\nyes3\nyes4\n"
    );

    test_program!(
        str_index,
        r#"BEGIN {
        print index("foobar", "foo"), index("ofoobar", "foo"), index("ozdffooobar", "foo"), index("ozdffooobar", "xxx")
        }"#,
        "1 2 5 0\n"
    );

    test_program!(
        pattern_1,
        r#"/y.*/"#,
        "yellow\nyells\nyard\n",
        @input "yellow\ndog\nyells\nin\nthe\nyard"
    );

    test_program!(
        pattern_2,
        r#"
        $1 ~ /\d+/ { print $2; }
        $1 ~ /blorg.*/ { print $3; }
        "#,
        "numbers\nare\nvery\nfun!\n",
        @input r#"1 numbers
        2 are
        blorgme not very
        3 fun!"#
    );

    test_program!(
        float_funcs,
        r#"BEGIN {
        cos(0);sin(0);atan(0);log(0);log2(0);log10(0);sqrt(0);atan2(0,0);
        print sqrt(4);
        print log10("100");
        print log2("32");
        print exp(1);
        }"#,
        // print uses OFMT ("%.6g") for non-integral values.
        "2\n2\n5\n2.71828\n"
    );

    test_program!(
        round_digits,
        r#"BEGIN {
        print round(4.4), round(3.14159), round(-2.5);
        print round(3.1415926, 2), round(3.14159, 0), round(-3.14159, 3);
        print round(1234.5, -2), round(2.675, 2), round(1.005, 2);
        print round("3.14159", 2), round("0x10"), round("abc", 2);
        print round(1.5e300, 10) == 1.5e300, round(1.5e300, -400), round(0.1, 400);
        print round(-log(0), -400), round(-log(0), 2), round(abs(log(-1)), 2);
        }"#,
        "4 3 -3\n3.14 3 -3.142\n1200 2.68 1\n3.14 16 0\n1 0 0.1\n+inf +inf +nan\n"
    );

    test_program!(
        round_digits_fields,
        r#"{ print round($1, $2) }"#,
        "3.14\n",
        @input "3.14159 2\n"
    );

    test_program!(
        intdiv0_func,
        r#"BEGIN {
        print intdiv0(10, 3);
        print intdiv0(10, 0);
        print intdiv0(7, 3), intdiv0(-7, 3), intdiv0(7, -3);
        print intdiv0("7.9", "3.9");
        x = 0; print intdiv0(-5, x);
        }"#,
        "3\n0\n2 -2 -2\n2\n0\n"
    );

    test_program!(
        explicit_split_fs,
        r#" BEGIN {
    split("where is all of this going", m1);
    for (i=1; i<=6; i++) print i, m1[i]
    }"#,
        "1 where\n2 is\n3 all\n4 of\n5 this\n6 going\n",
        @input "",
        @types [ m1 :: MapIntStr, i :: Int]
    );

    test_program!(
        explicit_split,
        r#" BEGIN {
    split("where-is-this-all-going", m1, "-");
    for (i=1; i<=6; i++) print i, m1[i]
    }"#,
        "1 where\n2 is\n3 this\n4 all\n5 going\n6 \n",
        @input "",
        @types [ m1 :: MapIntStr, i :: Int]
    );

    test_program!(
        flowy_operators,
        r#" BEGIN {
        x = 1 && 0
        y = x || 3;
        w = x || "0";
        z = 3 ? 5 : 0 ? 8 : 7
        print w, x, y, z
        }"#,
        "1 0 1 5\n"
    );

    test_program!(
        stdlib_failure_sets_errno,
        r#" BEGIN {
        d = digest("md5", "a"); print "[" ERRNO "]"
        d = digest("nope", "a"); print ERRNO
        ERRNO = ""; d = digest("nope", "a"); print ERRNO
        ERRNO = ""; s = gensub(/a/, "b", 0, "aa"); print s, "[" ERRNO "]"
        }"#,
        "[]\ndigest: unsupported algorithm \"nope\"\ndigest: unsupported algorithm \"nope\"\nba []\n"
    );

    test_program!(
        // Strings that cannot be strnums are true unless empty (POSIX); `??` still treats a
        // string that looks like a zero as missing.
        non_strnum_string_truthiness,
        r#" BEGIN {
        z = "0.0"
        if ("0.0") print "T"; else print "F"
        print !" 0", !"abc", !"", !"0x0", (z ? "T" : "F"), (z ?? "G")
        }"#,
        "T\n0 0 1 0 T G\n"
    );

    test_program!(
        map_contains,
        r#" BEGIN {
            m[0] = 1;
            m[1] = 2;
            if (0 in m) { print "yes 0!"; }
            if (1 in m) { print "yes 1!"; }
            if ("hi" in m) { print "no!"; }
            if (1)
            delete m[0]
            if (0 in m) { print "yes 2!"; }
        }"#,
        "yes 0!\nyes 1!\n",
        @input "",
        @types [m :: MapStrInt]
    );

    test_program!(
        map_clear,
        r#"BEGIN {
          m[1] = 2;
          for (k in m) print k, m[k]
          delete m
          for (k in m) print k, m[k]
        }"#,
        "1 2\n"
    );

    // Just want to make sure this compiles
    test_program!(map_clear_degenerate, r#"BEGIN { delete m; }"#, "");

    test_program!(
        function_keyword_overlap,
        r#"
        function down(i) { return i-1; } BEGIN { do { print down(3); } while(y--) ; }
        "#,
        "2\n"
    );

    test_program!(
        lengths,
        r#" BEGIN {
        h="12345"
        m[0]=1;m[1]=2;m[2]=3;
        print length(h), length(m)
        }"#,
        "5 3\n"
    );

    test_program!(
        division_parse,
        r#"BEGIN { a[0] = 4; t = 2; print "test/test\t" (a[0] / t)}"#,
        "test/test\t2\n"
    );

    test_program!(
        identity_function,
        r#"function id(x) { return x; }
        BEGIN { print 1, id(1) }"#,
        "1 1\n"
    );

    test_program!(
        degenerate_function,
        r#"function d(x) { a x; }
        BEGIN { print 1, d(1) }"#,
        "1 \n"
    );

    test_program!(
        basic_polymorphism,
        r#"function x(a, b) { return length(a) + b; }
        BEGIN {
            r0 = x(a, b)
            m[0]=0;
            r1 = x(m, 0)
            r2 = x(m, 1.5)
            r3 = x("hi", 2)
            print r0,r1,r2,r3
        }"#,
        "0 1 2.5 4\n",
        @input "",
        // `length(a) + b` adds two non-constant values, computed in floating point.
        @types [ r0 :: Float, r1 :: Float, r2 :: Float, r3 :: Float, m :: MapIntInt  ]
    );

    test_program!(
        recursion,
        r#"function fib(n) {
            if (n == 0 || n == 1) return n;
            return fib(n-1) + fib(n-2);
        }
        END {
        for (i=0; i<8; i++) {
            print fib(i);
        }
        }"#,
        "0\n1\n1\n2\n3\n5\n8\n13\n"
    );

    test_program!(
        print_in_function,
        r#"function print_all(a, b, c) {
            print a, b, c;
        }
        BEGIN {
            print_all(1, 2);
        }"#,
        "1 2 \n"
    );

    test_program!(
        polymorphic_recursion,
        r#"function X(a, b) {
            if (length(a) > 0) {
                return X("", 5.0+b);
            }
            return length(a) + b*b;
        }
        END {
            m[0]=0;
            print X(m, 2);
        }
        "#,
        "49\n"
    );

    test_program!(
        global_from_function,
        r#"function setx(a) { x=a; }
        END {
        setx(1); setx("2"); setx(3.5);
        print x;
        }
        "#,
        "3.5\n",
        @input "",
        @types [x :: Str]
    );

    test_program!(
        local_globals,
        r#"END { x = "hi"; x = 1; y = x; }"#,
        "",
        @input "",
        @types [y :: Int]
    );

    test_program!(
        printf_1,
        r#"BEGIN { x=1; y=2.5; z="hello";
        printf "%d %10s %d\n\n", x, z, y;}"#,
        "1      hello 2\n\n"
    );

    test_program!(
        printf_2,
        r#"BEGIN { x=1; y=2.5; z="hello";
        printf("%02d %10s %02o\n\n", x+231, z, y<x);}"#,
        "232      hello 00\n\n"
    );

    test_program!(
        printf_3,
        r#"BEGIN { x=1; y=2.5; z="hello";
        printf("%02d %10s %02o\n\n", x+231, z, y<x);
        printf("%02d %10s %02o %s %d\n\n", x+231, z, y<x, 2.56, "320");}"#,
        "232      hello 00\n\n232      hello 00 2.56 320\n\n"
    );

    test_program!(
        sprintf_1,
        r#"BEGIN { x=1; y=2.5; z="hello";
        print sprintf("%02d %10s %02o\n\n", x+231, z, y<x);
        print sprintf("%02d %10s %02o %s %d\n\n", x+231, z, y<x, 2.56, "320");}"#,
        "232      hello 00\n\n\n232      hello 00 2.56 320\n\n\n"
    );

    test_program!(
        comma_patterns,
        r#"
        /START/,/END/ { print; }
        "#,
        r#"START
Hello there
how are you
END
"#,
        @input r#"This won't get printed
START
Hello there
how are you
END
dont print this!
Or this"#
    );

    test_program!(
        comma_patterns_next,
        r#"
        /START/,/END/ { next; }
        { print; }
        "#,
        r#"This will get printed
and this!
this as well
"#,
        @input r#"This will get printed
START
this shant be printed
nor this
END
and this!
this as well"#
    );

    test_program!(
        basic_match_loc,
        r#"BEGIN {
        x=match("something that should match", /t.?h/)
        print x, RSTART, RLENGTH
        y=match("something that will not match", /xxx/)
        print y, RSTART, RLENGTH
        }"#,
        "5 5 2\n0 0 -1\n"
    );

    test_program!(
        ignorecase,
        r#"BEGIN {
        print ("ABC" ~ /abc/)
        IGNORECASE = 1
        print ("ABC" ~ /abc/), match("xxABC", /b+c/), RSTART, RLENGTH
        s = "FooBARfoo"; n = gsub(/foo/, "x", s); print n, s
        # A single-character separator is literal and keeps its case, as in gawk.
        print split("aXbxc", a, "x"), split("aXbxc", a, "[x]")
        # A single-character regex literal is a regex, and ignores case.
        print split("aXbxc", a, /x/), split("a.b", a, /./), split("a/b", a, /\//)
        # String comparisons and index() ignore case too.
        print ("ABC" == "abc"), ("ABC" != "abc"), ("abc" < "ABD"), ("B" > "a"), ("ÉTÉ" == "été")
        print index("ABC", "b"), index("xxÉTÉ", "été"), index("ABC", "z")
        switch ("ABC") { case "abc": print "case"; break; default: print "default" }
        IGNORECASE = 0
        print ("ABC" ~ /abc/), ("ABC" == "abc"), index("ABC", "b"), split("aXbxc", a, /x/)
        }"#,
        "0\n1 4 4 2\n2 xBARx\n2 3\n3 4 2\n1 0 1 1 1\n2 3 0\ncase\n0 0 0 2\n"
    );

    test_program!(degenerate_map, r#"BEGIN { print m[1]; }"#, "\n");

    test_program!(
        substitutions,
        r#"BEGIN {
        x="hi there"
        y="snow ball"
        xr=sub(/h./,"b",x)
        yr=gsub(/l/,"na",y)
        print x, xr, y, yr;
        }"#,
        "b there 1 snow banana 2\n"
    );

    test_program!(
        map_substitutions,
        r#"BEGIN {
        m[1] = "snow ball";
        yr=gsub(/l/,"na",m[1])
        print m[1], yr;
        }"#,
        "snow banana 2\n"
    );

    test_program!(
        map_lookup_adds_key,
        r#"BEGIN { m[1]; h["hi"]; print (1 in m), (2 in m), ("hi" in h), ("hello" in h); }"#,
        "1 0 1 0\n"
    );

    test_program!(
        add_zero_prints_float,
        r#"{ print $2 + 1; }"#,
        "3.5\n",
        @input "x 2.5\n"
    );

    test_program!(
        bitwise_operators,
        r#"BEGIN {
        print xor(1,3);
        print or(1, 3);
        print compl(1);
        print lshift(1, 8);
        print rshift(256, 8);
        print rshift(5, 1);
        print rshiftl(-1, 62);
        }"#,
        "2\n3\n18014398509481982\n256\n1\n2\n3\n"
    );

    test_program!(
        bitwise_large_values,
        r#"BEGIN {
        print and(2^63, 1), and(1 + 2^62, 2^62 + 2^63) == 2^62, lshift(1, 62);
        print lshift(1, 64), rshiftl(-1, 64), rshift(8, 64), lshift(1, 100), rshift(1, 100);
        n = 64; x = 1;
        print lshift(x, n), rshift(x, n), rshiftl(-x, n);
        print compl(0), compl(1.5), compl(2^53), compl(2^54), compl(lshift(1, 63));
        print and(lshift(1, 63), 1), and(-0, 1), and(lshift(3, 62), lshift(1, 62)) == 2^62;
        }"#,
        "0 1 4611686018427387904\n0 0 0 0 0\n0 0 0\n\
         9007199254740991 18014398509481982 9007199254740991 9007199254740991 9007199254740991\n\
         0 0 1\n"
    );

    test_program!(
        column_substitutions,
        r#"{
        yr=gsub(/l/,"na")
        print $0, yr
        sub(/banana/, "globe", $2);
        print;
        }"#,
        "snow banana 2\nsnow globe\n",
        @input "snow ball"
    );

    test_program!(
        substrings,
        r#"BEGIN {
        s="this is a string";
        print(
            sprintf("[%s]", substr(s, 1, 1)),
            substr(s, 6, 4),
            substr(s, -20, 4),
            substr(s, 11, 100),
            substr(s, 11),
        );
    }"#,
        "[t] is a this string string\n"
    );
    test_program!(
        out_of_range_substr,
        r#"BEGIN { print substr("hi", 5, 10); }"#,
        "\n"
    );

    test_program!(
        arithmetic,
        r#"BEGIN { print 1+1; print 1+2*7; print 1+2*7^3; print 1+2*7^3*4; }"#,
        "2\n15\n687\n2745\n"
    );

    test_program!(
        global_variable_only_printed,
        r#"function unused() { return xyz; } BEGIN { print "hi", xyz; }"#,
        "hi \n"
    );

    test_program!(
        int_conversions,
        r#"BEGIN {
        x="123.456"
        y=int(x) + 2
        z=int(x+2.6)
        print y, z, 0XFea6, -0x63abc, hex("0xFFww"), hex("DEADBEEF");
    }"#,
        "125 126 65190 -408252 255 3735928559\n"
    );

    test_program!(
        binary_octal_literals,
        r#"BEGIN {
        local n = 0b101010
        print(n)
        local m = 0o52
        print m, 0B1111_0000, 0O777, -0b11, 0b1 + 0o7, 0b11 * 2
        print strtonum("0b101010"), strtonum("0o52"), strtonum("0B11"), strtonum("0O17"), strtonum("017"), strtonum("-0b1")
        for (i in 0b1..0b11) printf "%d ", i
        print ""
    }"#,
        "42\n42 240 511 -3 8 6\n42 42 3 15 15 0\n1 2 \n"
    );

    test_program!(
        basic_subsep,
        "BEGIN { m[1,2] = 3; for (k in m) { split(k, arr, SUBSEP); print arr[1], arr[2], m[k]; } }",
        "1 2 3\n"
    );

    test_program!(
        function_locals,
        r#"function p(n,  i,res) {
            for (i=0;i<n;i++) res+=i;
            return res;
        }
        { SUM += p($1+0); }
        END { print SUM; }"#,
        "6\n",
        @input "4"
    );

    test_program!(
        filter_newline,
        "$1 == 2\n",
        "2\n2\n",
        @input "4\n3\n2\n3\n2\n3\n"
    );

    test_program!(
        scientific_notation,
        "$1 <= 1e-8",
        r#"6.18163e-27
1.80782e-40
1.92843e-09
7.37465e-39
"#,
        @input "6.18163e-27\n1.80782e-40\n2.38296e-05\n1.92843e-09\n7.37465e-39\n"
    );

    test_program!(
        gensub_basic,
        r#"{$0 = gensub("(Hello), ([a-zA-Z]+)", "\\2", "g", $0)}; {print}"#,
        "Joe\nNick\nBye, Joe\nRick\nBye, Rich\n",
        @input "Hello, Joe\nHello, Nick\nBye, Joe\nHello, Rick\nBye, Rich\n"
    );

    test_program!(
        gensub_first,
        r#"BEGIN { v = "1234"; v = gensub("([0-9])([0-9])", "\\2", "1", v); print v}"#,
        "234\n"
    );

    test_program!(
        gensub_second,
        r#"BEGIN { v = "1234"; v = gensub("([0-9])([0-9])", "\\2", "2", v); print v}"#,
        "124\n"
    );

    test_program!(
        gensub_third, // this matches nothing
        r#"BEGIN { v = "1234"; v = gensub("([0-9])([0-9])", "\\2", "3", v); print v}"#,
        "1234\n"
    );

    test_program!(
        gensub_on_input, // this matches nothing
        r#"{print gensub("a", "b", "g")}"#,
        "bbobb\n",
        @input "aboba\n"
    );

    test_program!(
        fstring_vars,
        r#"BEGIN { name = "world"; n = 3; print f"Hello, {name}! n={ n } {{x}} {x+1} {}" }"#,
        "Hello, world! n=3 {x} 1 {}\n"
    );

    test_program!(
        fstring_exprs,
        r#"BEGIN { a["k"] = 7; x = 2; print f"{x * 3 + 1}|{toupper(\"ab\")}|{a[\"k\"]}|{x > 1 ? \"big\" : \"small\"}|{length(\"}{\")}" }"#,
        "7|AB|7|big|2\n"
    );

    test_program!(
        fstring_format_spec,
        r#"BEGIN { p = 3.14159; n = 42; s = "ab"; print f"[{p:.2f}][{n:5d}][{n:<5}][{s:>4}][{n:05}][{s:*^6}][{n:x}][{n:+d}][{0.256:.1%}][{s:-<4}][{p:8.3e}][{\"hello\":.2}]" }"#,
        "[3.14][   42][42   ][  ab][00042][**ab**][2a][+42][25.6%][ab--][3.142e+00][he]\n"
    );

    test_program!(
        fstring_grouping,
        r#"BEGIN { n = 1234567; p = -1234567.891; print f"[{n:,}][{n:_}][{p:,.2f}][{n:>12,d}][{1234:08,}][{p:_.1f}][{0.12345:,.1%}][{123:,}][{\"ab\":,}][{n:+,d}][{n:*^13,}]" }"#,
        "[1,234,567][1_234_567][-1,234,567.89][   1,234,567][0,001,234][-1_234_567.9][12.3%][123][ab][+1,234,567][**1,234,567**]\n"
    );

    test_program!(
        fstring_record_exprs,
        r#"{ print f"{NR+1}: {$1 * 2:6.1f} {$NF:>3}" }"#,
        "2:    3.0   c\n",
        @input "1.5 b c\n"
    );

    test_program!(
        fstring_fields,
        r#"{ print f"{$1}-{$NF} NR={NR}\t\"{$0}\"" }"#,
        "a-c NR=1\t\"a b c\"\n",
        @input "a b c\n"
    );

    test_program!(
        fstring_is_string,
        r#"BEGIN { x = 5; y = f"{x}"; print length(y), f"" "z", f"plain" }"#,
        "1 z plain\n"
    );

    // `abs`/`ceil`/`floor` are native instructions in the Cranelift backend; check the IEEE 754
    // edge cases against the bytecode interpreter.
    test_program!(
        abs_ceil_floor_edge_cases,
        r#"BEGIN {
    nan = abs(log(-1)); inf = -log(0)  # abs: the sign of log(-1)'s NaN is platform-dependent
    print abs(-0.0), floor(-0.5), ceil(-0.5), (atan2(0, ceil(-0.5)) > 3), (atan2(0, abs(-0.0)) > 3)
    print abs(-2.5), floor(-1.5), ceil(-1.5), floor(2.5), ceil(2.5)
    print abs(nan), floor(nan), ceil(nan), abs(-inf), floor(-inf), ceil(inf)
}"#,
        "0 -1 0 1 0\n2.5 -2 -1 2 3\n+nan +nan +nan +inf -inf +inf\n"
    );

    // Comparisons used as values and as branch conditions, including NaN (ordered comparisons).
    test_program!(
        compare_as_value_and_branch,
        r#"BEGIN {
    nan = log(-1)
    x = (5 > 3); y = (1.5 >= 2); print x, y, x + y + (nan == nan) + (nan < 1)
    if (nan < 1) print "bad"; else print "ok"
    if (!(2 > 1)) print "bad"; else print "ok"
    n = 0; for (i = 0; i < 10; i++) if (i % 3 == 0) n++
    w = 0; while (w < 5) w++
    a["x"]; a["y"]; a["z"]; c = 0; for (k in a) c++
    print n, w, c
}"#,
        "1 0 1\nok\nok\n4 5 3\n"
    );

    // min/max take any number of items (2 or more), compared together: as numbers if all are
    // numeric, otherwise as strings. An empty string is an item like any other.
    test_program!(
        min_max_variadic,
        r#"BEGIN {
    print min(3, 1), max(3, 1), min(3, 1, 2), max(3, 1, 2)
    print min(4, 2, 8, 1, 5), max(4, 2, 8, 1, 5), max(1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11)
    print max("A", "B", "c", "d", "e"), min("b", "c", "a", "d")
    print min(10, 9, "x", 2), max(10, 9, "x", 2)
    print "[" min("b", "a", "") "]", "[" max("", "a", "b", "") "]"
    x = -1.5; print min(x, 0, x + 1, 2), max(x, -2, -3, -4)
}"#,
        "1 3 1 3\n1 8 11\ne a\n10 x\n[] [b]\n-1.5 -1.5\n"
    );

    // Numbers keep their value: integers give an integer and numbers a number (computed with all
    // their digits, printed with OFMT), so a running `max(m, x)` stays a number; with a string
    // among them, all of them are text (`max("0x20", 10)` is 0x20). A NaN gives way.
    test_program!(
        min_max_numbers_keep_their_value,
        r#"BEGIN {
    OFMT = "%.10g"
    print min(1234567.81, 1234567.89) * 100, max(1234567.81, 1234567.89)
    x = 9007199254740992; x++; print max(x, 1), min(x, x + 1)
    print typeof(max(1, 2)), typeof(max(1.5, 2)), typeof(max("a", 1)), (max(0, 0) ? "T" : "F")
    print max("0x20", 10), max(" 5", 10)
    nan = log(-1); print max(nan, 1), min(1, nan, 0.5)
}
{ m = max(m, $1 * 1) }
END { print m }"#,
        "123456781 1234567.89\n9007199254740993 9007199254740993\nnumber number string F\n0x20 10\n1 0.5\n1234567.89\n",
        @input "3\n1234567.89\n2\n",
        @types [x :: Int]
    );

    // The result is one of the arguments, so it is a strnum if they are (fields, `split`, numbers
    // converted because another argument is text): it compares as a number, as the result of the
    // user function `mx` does. String constants stay strings.
    test_program!(
        min_max_results_are_strnums,
        r#"function mx(a, b) { return a > b ? a : b }
{
    print (max($1, $2) > 9), (mx($1, $2) > 9), (min($1, $2) < 10), (max($1, $2, 3) == 10.0)
    print (max(5, $2) > 10), (max(NR, $1) > 9), (max($2 + 0.5, $1) > 9.5)
    print (max($3, $3) ? "T" : "F"), (min($1, $3) ? "T" : "F"), typeof(max($1, $2)), typeof(max($1, "x"))
    print (max("10", "9") > 9), (max($1 "", $2 "") > 9), (max("0", "0") ? "T" : "F")
    n = split("10 9", a); x = max(a[1], a[2]); b["k"] = x; print (x > 9), (b["k"] > 9)
    m = max(m, $1); lo = NR == 1 ? $1 : min(lo, $1)
}
END { print m, (m > 9), lo, (lo < 10) }"#,
        "1 1 1 1\n0 1 1\nF F strnum string\n0 0 T\n1 1\n10 1 10 0\n",
        @input "10 9 0\n"
    );

    // The parts of a text taken apart by a parsing function compare as numbers when they look like
    // numbers, as those of `split` do ("10" < "9" as strings), are false when they look like zero
    // and sort as numbers.
    test_program!(
        parsed_parts_are_strnums,
        r#"function ver(s) { return semver(s) }
function t(name, v, zero) { print name, typeof(v), (v > 9), (v < 9.5), (zero ? "T" : "F") }
BEGIN {
    m = ver("1.10.0"); print "semver", typeof(m["minor"]), (m["minor"] > 9), (m["patch"] ? "T" : "F")
    m = record("p{x=10,y=0}"); print "record", typeof(m["x"]), (m["x"] > 9), (m["y"] ? "T" : "F")
    m = message("p{x=10,y=0}(10)"); print "message", (m["x"] > 9), (m["_body"] > 9), (m["y"] ? "T" : "F")
    m = path("/no/such/10"); print "path", typeof(m["file_stem"]), (m["file_stem"] > 9), (m["exists"] ? "T" : "F")
    m = data_url("data:,10"); print "data_url", typeof(m["data"]), (m["data"] > 9)
    m = variant("week(10)"); print "variant", typeof(m["value"]), (m["value"] > 9), typeof(m["name"])
    a = tuple("(10,0,x)"); t("tuple", a[1], a[2]); print typeof(a[3]), (a[3] > 9)
    a = parse_array("[10,0]"); t("parse_array", a[1], a[2])
    a = func("g(10,0)"); t("func", a[1], a[2])
    a = words("10 0"); t("words", a[1], a[2])
    a = lines("10\n0"); t("lines", a[1], a[2])
    a = shlex("10 0"); t("shlex", a[1], a[2])
    a = chars("90"); print "chars", typeof(a[1]), (a[1] < 10), (a[2] ? "T" : "F")
    a = words("10 9 100"); n = asort(a); print a[1], a[2], a[3]
    # {"admin":false,"level":10}
    m = dejwt("k", "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJhZG1pbiI6ZmFsc2UsImxldmVsIjoxMH0.-znhzKY9WTLRi_DLwiGMf3Z3ys-0Dyq2RQnvUeVPIXc")
    print "dejwt", typeof(m["level"]), (m["level"] > 9), (m["admin"] ? "T" : "F")
}"#,
        "semver strnum 1 F\nrecord strnum 1 F\nmessage 1 1 F\npath strnum 1 F\ndata_url strnum 1\n\
         variant strnum 1 string\ntuple strnum 1 0 F\nstring 1\nparse_array strnum 1 0 F\n\
         func strnum 1 0 F\nwords strnum 1 0 F\nlines strnum 1 0 F\nshlex strnum 1 0 F\n\
         chars strnum 1 F\n9 10 100\ndejwt strnum 1 F\n"
    );

    // An array returned by a function or chosen by a condition keeps what is known of its values:
    // strnums, and the numbers of the fields read through it (which are the only ones split).
    test_program!(
        array_results_share_values,
        r#"function parse_json(s) { return from_json(s) }
function parts(s,  a) { split(s, a); return a }
function consts(  a) { a[1] = "10"; a[2] = "0"; return a }
function shared() { return g }
function third(  a) { a[1] = 3; return a }
{
    m = parse_json("{\"n\":10}"); a = parts("10 0"); c = consts()
    print (m["n"] > 9), (a[1] > 9), (a[2] ? "T" : "F"), (c[1] > 9), (c[2] ? "T" : "F")
    b = parts("10 0"); d = NR ? a : b; if (NR > 1) e = a; else e = b
    print (d[1] > 9), (e[1] > 9), (e[2] ? "T" : "F")
    g["x"] = "s"; h = shared(); h["n"] = $5; print (g["n"] > 9)
    t = third(); print "[" $(t[1]) "]"
    p[1] = 2; q[1] = 4; u = NR ? p : q; print "[" $(u[1]) "]"
}"#,
        "1 1 F 0 T\n1 1 F\n1\n[c]\n[b]\n",
        @input "a b c d 10\n"
    );

    // `uniq` returns values of its array: strnums only if the array may hold them.
    test_program!(
        uniq_keeps_strnums,
        r#"BEGIN {
    split("10 9 10 0", a); u = uniq(a); print length(u), typeof(u[3]), (u[3] > 9), (u[1] ? "T" : "F")
    b[1] = "10"; b[2] = "0"; v = uniq(b); print length(v), typeof(v[2]), (v[2] > 9), (v[1] ? "T" : "F")
    c[1] = 10; c[2] = 0; w = uniq(c); print length(w), typeof(w[2]), (w[2] > 9), (w[1] ? "T" : "F")
}"#,
        "3 strnum 1 F\n2 string 0 T\n2 number 1 F\n"
    );

    // `length` takes an array chosen by a conditional (gawk does not), and an uninitialized branch
    // is "" there and in the arguments that keep all the digits of a number (see `uninit`). The
    // rest is in the compat case `03-uninit-conditional`.
    test_program!(
        conditional_read_as_string,
        r#"function pick(c, p, q) { return length(c ? p : q) }
function none(c) { if (c) return 1 }
function fill(p, n) { for (; n > 0; n--) p[n] = n }
function arr(c) { return c ? from_json("[1,2]") : from_json("[7]") }
BEGIN {
    n = split("x y z", a); split("p", b); fill(d, 4); fill(e, 5); j = arr(0)
    print length(n ? a : b), length(n ? b : a), pick(1, a, b), pick(0, a, b)
    print length(n ? from_json("[1,2]") : b), length(n ? "abc" : u), length(n ? u : 10), length(n ? none(0) : 10)
    print length(n ? d : e), length(n ? e : d), length(n ? j : arr(1)), length(n ? arr(1) : j)
    print length(n ? none(0) : v), length(n ? v : none(0)), length(n ? v : w), length(n ? u : v)
    print json_set("{}", "a", (n ? 1234567.89 : u)), json_set("{}", "a", (n ? u : 1234567.89))
    print "[" match (n) { 3 => u, _ => 1 } "]"
    u = 5; print length(n ? u : 10), "[" (n ? u : 10) "]"
}"#,
        "3 1 3 1\n2 3 0 0\n4 5 1 2\n0 0 0 0\n{\"a\":1234567.89} {\"a\":\"\"}\n[]\n1 [5]\n"
    );

    // A number passed to a DataFrame function, as `json_set`'s value or to `row_hash` keeps all
    // its digits (CONVFMT's `%.6g` made 1234567.89 1.23457e+06), whatever CONVFMT is.
    test_program!(
        data_arguments_keep_all_digits,
        r#"BEGIN {
    d = df_new("x:double,s"); df_append(d, 1234567.89, 1234567.89); df_append(d, 1234568, 0.1 + 0.2)
    print df_to_json(d)
    print df_nrow(df_filter(d, "x > @m", "m", 1234567.5)), df_nrow(df_filter(d, "x == @m", "m", 1234567.89))
    print json_set("{}", "a", 1234567.89), (row_hash(1234567.89) == row_hash(1234567.81))
    CONVFMT = "%.2f"; df_append(d, 0.125, 2.5); print df_get(d, 3, "x"), df_get(d, 3, "s"), df_get(d, 1, "s") - 1234567
}"#,
        "[{\"x\":1234567.89,\"s\":\"1234567.89\"},{\"x\":1234568,\"s\":\"0.30000000000000004\"}]\n2 1\n{\"a\":1234567.89} 0\n0.125 2.5 0.89\n"
    );

    // An array of numbers passed to the database functions or `df_from_array` keeps its type (it
    // is not made an array of CONVFMT text): they read a copy with the numbers as exact text,
    // which SQLite binds as numbers. An array of strings is passed as it is.
    test_program!(
        numeric_arrays_reach_sqlite_and_df_from_array_exactly,
        r#"BEGIN {
    p[1] = 1234567.89; p[2] = 42; r = sqlite_query(":memory:", "select ?1, typeof(?1), ?2, typeof(?2)", p); print r[1]
    c["a"] = 1234567.89; c["b"] = 2; print df_to_json(df_from_array(c, "k,v"))
    split("x 7", q); r = sqlite_query(":memory:", "select ?1, ?2", q); print r[1]
}"#,
        "1234567.89,real,42,integer\n[{\"k\":\"a\",\"v\":\"1234567.89\"},{\"k\":\"b\",\"v\":\"2\"}]\nx,7\n",
        @input "",
        @types [p :: MapIntFloat, c :: MapStrFloat, q :: MapIntStr]
    );

    // bucket(x, e1, e2, ...): the 1-based index of the interval [e(i), e(i+1)) holding x, else 0.
    test_program!(
        bucket_intervals,
        r#"BEGIN {
    print bucket(5, 0, 10, 20, 30), bucket(15, 0, 10, 20, 30), bucket(50, 0, 10, 20, 30)
    print bucket(0, 0, 10, 20, 30), bucket(10, 0, 10, 20, 30), bucket(29.9, 0, 10, 20, 30), bucket(30, 0, 10, 20, 30)
    print bucket(-1, 0, 10), bucket(0.5, 0, 1), bucket(-2.5, -5, -2, 0, 2.5), bucket("7", 0, "5", 10)
    x = 3; e = 2; print bucket(x * 2, 0, e, e * 2, e * 4), bucket(x, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11)
}
{ printf "%d ", bucket($1, 0, 18, 40, 65) }
END { print "" }"#,
        "1 2 0\n1 2 3 0\n0 1 1 2\n3 3\n1 2 2 3 0 0 \n",
        @input "5\n18\n39.5\n64\n65\n-3\n"
    );

    // row_hash(c1, c2, ...): a stable xxh64 hash of the columns, keeping their boundaries.
    test_program!(
        row_hash_columns,
        r#"BEGIN {
    a = row_hash("a", "bc"); b = row_hash("a", "bc")
    print (a == b), (a != row_hash("ab", "c")), (row_hash("", "x") != row_hash("x", ""))
    print (row_hash(1) == row_hash("1")), (row_hash(2.5, "") == row_hash("2.5", "")), (row_hash("a" SUBSEP "b") != row_hash("a", "b"))
    x = 3; print (row_hash(x * 2, "k") == row_hash("6", "k")), (row_hash(x) == row_hash(3)), int(a) == a
}
!seen[row_hash($1, $2)]++ { n++ }
END { print n }"#,
        "1 1 1\n1 1 1\n1 1 1\n3\n",
        @input "a b 1\na b 2\nab c 3\na bc 4\n"
    );

    test_program!(map_global_var, r#"
BEGIN {
	unused_string_map["a"] = "abc"
}

function do_something(v) {
	return v
}

{ print do_something($0) }
    "#,
        "hello\n",
        @input "hello\n"
    );

    // TODO test more operators, consider more edge cases around functions
}

#[cfg(all(feature = "unstable", test))]
mod bench {
    extern crate test;
    use super::*;
    use test::{Bencher, black_box};

    // TODO if we ever want to benchmark stdin, the program_only benchmarks here will not work,
    // because "reset" does not work on stdin today.
    macro_rules! bench_program {
        ($desc:ident, $e:expr) => {
            bench_program!($desc, $e, @input "");
        };
        ($desc:ident, $e:expr, @input $inp:expr) => {
            mod $desc {
                use super::*;
                mod bytecode {
                    use super::*;
                    #[bench]
                    fn end_to_end(b: &mut Bencher) {
                        b.iter(|| {
                            black_box(bench_program($e, $inp, Escaper::Identity, ExecutionStrategy::Serial).unwrap());
                        });
                    }
                    #[bench]
                    fn program_only(b: &mut Bencher) {
                        let strat = ExecutionStrategy::Serial;
                        let a = Arena::default();
                        let prog = parse_program($e, &a, Escaper::Identity, strat).unwrap();
                        let (mut interp, fake_fs) =
                            compile_program(&a, prog, $inp, Escaper::Identity, strat).unwrap();
                        b.iter(|| {
                            black_box(
                                run_prog_nodebug(
                                    &mut interp,
                                    fake_fs.clone(),
                                ).unwrap()
                            );
                            interp.reset();
                            fake_fs.stdout.clear();
                        });
                    }
                }
            }
        };
    }

    // Looks to be memory corruption somewhere in this benchmark.
    bench_program!(
        str_movs_split,
        r#"END {
            S="It is a truth universally acknowledged, that a single man in possession of a good fortune, must be in want of a wife.  However little known the feelings or views of such a man may be on his first entering a neighbourhood, this truth is so well fixed in the minds of the surrounding families, that he is considered the rightful property of some one or other of their daughters.  “My dear Mr. Bennet,” said his lady to him one day, “have you heard that Netherfield Park is let at last?” Mr. Bennet replied that he had not.  “But it is,” returned she; “for Mrs. Long has just been here, and she told me all about it.” Mr. Bennet made no answer.  “Do you not want to know who has taken it?” cried his wife impatiently.  “You want to tell me, and I have no objection to hearing it.” This was invitation enough.  “Why, my dear, you must know, Mrs. Long says that Netherfield is taken by a young man of large fortune from the north of England; that he came down on Monday in a chaise and four to see the place, and was so much delighted with it, that he agreed with Mr. Morris immediately; that he is to take possession before Michaelmas, and some of his servants are to be in the house by the end of next week.”"
            n=split(S, words)
            for (i=0; i<n; i++) {
                word = words[i]
                if (word ~ /[a-zA-Z]*/) {
                    concat = concat "~" words[i];
                }
            }
            print concat;
        }"#
    );

    bench_program!(
        sum_integer_10k,
        r#"END { for (i=0; i<10000; i++) {SUM += i;}; print SUM }"#
    );
    bench_program!(
        sum_integer_hist_10k,
        r#"END { for (i=0; i<10000; i++) {SUMS[i]++; SUM += i;}; print SUM }"#
    );
    bench_program!(
        sum_integer_str_hist_10k,
        r#"END { for (i=0; i<10000; i++) {SUMS[i ""]++; SUM += i;}; print SUM }"#
    );
    bench_program!(
        recursive_fib_15,
        r#"
function fib(n) {
if (n == 0 || n == 1) {
return n;
}
return fib(n-1) + fib(n-2);
}
END { print fib(15); }"#
    );
}
