//! This module exposes core runtime functionality to generated code.
//!
//! There is quite a lot of code here at this point, but most of it is "glue". Where possible we
//! try and hew closely to the steps in the `interp` module, with most functionality in the
//! underlying runtime library.
use super::{Backend, FunctionAttr, Sig};
use crate::runtime::{
    self, ChainedReader, FileRead, Float, Int, IntMap, Line, LineReader, RegexCache, Str, StrMap,
    config_util, date_time, encoding, faker, jev_functions, kv, logging, math_util, network,
    os_util,
    printf::FormatArg,
    splitter::{
        batch::{ByteReader, CSVReader, WhitespaceOffsets},
        chunk::{ChunkProducer, OffsetChunk},
        grok::GrokReader,
        jsonl::JsonlReader,
        message::MessageReader,
        regex::RegexSplitter,
    },
    string_util,
};
use crate::{
    builtins::Variable,
    common::{CancelSignal, Cleanup, FileSpec, Notification, Result},
    compile::Ty,
    parsing::{CallFrame, render_runtime_error},
    pushdown::FieldSet,
};

use crate::runtime::awk_regex::AwkRegex;
use libc::c_void;
use paste::paste;
use rand::{self, RngExt};
use smallvec;

use std::convert::TryFrom;
use std::io;
use std::mem;
use std::slice;
use std::time::SystemTime;

type SmallVec<T> = smallvec::SmallVec<[T; 4]>;

// We don't use u128 as there's a warning that the ABI is not stable. We're in big trouble if our
// version of LLVM disagrees with Rust on the representation of a 128-bit integer, but our tests
// _should_ catch any incompatibilities that arise on that front.
//
// TODO: what steps can we take to move the "should" above to "will"?
#[repr(C)]
pub struct U128(u64, u64);

/// Lazily registers all runtime functions with the given LLVM module and context.
pub(crate) fn register_all(cg: &mut impl Backend) -> Result<()> {
    let int_ty = cg.get_ty(Ty::Int);
    let float_ty = cg.get_ty(Ty::Float);
    let str_ty = cg.get_ty(Ty::Str);
    let rt_ty = cg.void_ptr_ty();
    let fmt_args_ty = cg.ptr_to(int_ty.clone());
    let fmt_tys_ty = cg.ptr_to(cg.u32_ty());
    // we assume that maps are all represented the same
    let map_ty = cg.get_ty(Ty::MapIntInt);
    let str_ref_ty = cg.ptr_to(str_ty.clone());
    let pa_args_ty = cg.ptr_to(str_ref_ty.clone());
    let iter_int_ty = cg.ptr_to(int_ty.clone());
    let iter_str_ty = str_ref_ty.clone();
    macro_rules! register_inner {
        ($name:ident, [ $($param:expr),* ], [$($attr:tt),*], $ret:expr) => {
            cg.register_external_fn(
                stringify!($name),
                c_str!(stringify!($name)) as *const _,
                $name as *const u8,
                Sig {
                    attrs: &[$(FunctionAttr::$attr),*],
                    args: &mut [$($param.clone()),*],
                    ret: $ret,
                }
            )?;
        };
    }
    macro_rules! wrap_ret {
        ([]) => {
            None
        };
        ($ret:tt) => {
            Some($ret.clone())
        };
    }
    macro_rules! register {
        ($name:ident ($($param:expr),*); $($rest:tt)*) => {
            register!($name($($param),*) -> []; $($rest)*);
        };
        ($name:ident ($($param:expr),*) -> $ret:tt; $($rest:tt)*) => {
            register!([] $name($($param),*) -> $ret; $($rest)*);
        };
        ([$($attr:tt),*] $name:ident ($($param:expr),*) -> $ret:tt; $($rest:tt)*) => {
            register_inner!($name, [ $($param),* ], [$($attr),*], wrap_ret!($ret));
            register!($($rest)*);
        };
        () => {};
    }

    register! {
        ref_str(str_ref_ty);
        drop_str(str_ref_ty);
        drop_str_slow(str_ref_ty, int_ty);
        ref_map(map_ty);
        [ReadOnly] int_to_str(int_ty) -> str_ty;
        // Not ReadOnly: these depend on CONVFMT and OFMT.
        float_to_str(float_ty) -> str_ty;
        float_to_str_ofmt(float_ty) -> str_ty;
        [ReadOnly] float_to_str_exact(float_ty) -> str_ty;
        [ReadOnly] str_to_int(str_ref_ty) -> int_ty;
        [ReadOnly] float_to_bits(float_ty) -> int_ty;
        [ReadOnly] complement(int_ty) -> int_ty;
        [ReadOnly] hex_str_to_int(str_ref_ty) -> int_ty;
        [ReadOnly] str_to_float(str_ref_ty) -> float_ty;
        [ReadOnly] str_len(str_ref_ty) -> int_ty;
        [ReadOnly] len_str(str_ref_ty) -> int_ty;
        starts_with_const(str_ref_ty, rt_ty, int_ty) -> int_ty;
        concat(str_ref_ty, str_ref_ty) -> str_ty;
        concat_n(pa_args_ty, int_ty) -> str_ty;
        [ReadOnly] match_pat(rt_ty, str_ref_ty, str_ref_ty) -> int_ty;
        [ReadOnly] match_const_pat(str_ref_ty, rt_ty) -> int_ty;
        [ReadOnly] match_pat_loc(rt_ty, str_ref_ty, str_ref_ty) -> int_ty;
        [ReadOnly] match_const_pat_loc(rt_ty, str_ref_ty, rt_ty) -> int_ty;
        [ReadOnly] substr_index(str_ref_ty, str_ref_ty) -> int_ty;
        [ReadOnly] substr_last_index(str_ref_ty, str_ref_ty) -> int_ty;
        subst_first(rt_ty, str_ref_ty, str_ref_ty, str_ref_ty) -> int_ty;
        subst_all(rt_ty, str_ref_ty, str_ref_ty, str_ref_ty) -> int_ty;
        gen_subst(rt_ty, str_ref_ty, str_ref_ty, str_ref_ty, str_ref_ty) -> str_ty;
        subst_first_const(rt_ty, rt_ty, str_ref_ty, str_ref_ty) -> int_ty;
        subst_all_const(rt_ty, rt_ty, str_ref_ty, str_ref_ty) -> int_ty;
        gen_subst_const(rt_ty, rt_ty, str_ref_ty, str_ref_ty, str_ref_ty) -> str_ty;
        escape_csv(str_ref_ty) -> str_ty;
        escape_tsv(str_ref_ty) -> str_ty;
        substr(str_ref_ty, int_ty, int_ty) -> str_ty;
        [ReadOnly] char_at(str_ref_ty, int_ty) -> str_ty;
        [ReadOnly] chars(str_ref_ty) -> map_ty;
        [ReadOnly] last_part(str_ref_ty, str_ref_ty) -> str_ty;
        [ReadOnly] get_col(rt_ty, int_ty) -> str_ty;
        [ReadOnly] join_csv(rt_ty, int_ty, int_ty) -> str_ty;
        [ReadOnly] join_tsv(rt_ty, int_ty, int_ty) -> str_ty;
        [ReadOnly] record_csv(rt_ty) -> str_ty;
        [ReadOnly] record_tsv(rt_ty) -> str_ty;
        [ReadOnly] join_cols(rt_ty, int_ty, int_ty, str_ref_ty) -> str_ty;
        [ReadOnly] to_upper_ascii(str_ref_ty) -> str_ty;
        [ReadOnly] to_lower_ascii(str_ref_ty) -> str_ty;
        set_col(rt_ty, int_ty, str_ref_ty);
        split_int(rt_ty, str_ref_ty, map_ty, str_ref_ty) -> int_ty;
        split_str(rt_ty, str_ref_ty, map_ty, str_ref_ty) -> int_ty;
        split_int_const(str_ref_ty, map_ty, rt_ty) -> int_ty;
        split_str_const(str_ref_ty, map_ty, rt_ty) -> int_ty;
        split_seps_int_int(rt_ty, str_ref_ty, map_ty, str_ref_ty, map_ty) -> int_ty;
        split_seps_int_str(rt_ty, str_ref_ty, map_ty, str_ref_ty, map_ty) -> int_ty;
        split_seps_str_int(rt_ty, str_ref_ty, map_ty, str_ref_ty, map_ty) -> int_ty;
        split_seps_str_str(rt_ty, str_ref_ty, map_ty, str_ref_ty, map_ty) -> int_ty;
        patsplit_int_int(rt_ty, str_ref_ty, map_ty, str_ref_ty, map_ty) -> int_ty;
        patsplit_int_str(rt_ty, str_ref_ty, map_ty, str_ref_ty, map_ty) -> int_ty;
        patsplit_str_int(rt_ty, str_ref_ty, map_ty, str_ref_ty, map_ty) -> int_ty;
        patsplit_str_str(rt_ty, str_ref_ty, map_ty, str_ref_ty, map_ty) -> int_ty;
        split_seps_const_int_int(rt_ty, str_ref_ty, map_ty, rt_ty, map_ty) -> int_ty;
        split_seps_const_int_str(rt_ty, str_ref_ty, map_ty, rt_ty, map_ty) -> int_ty;
        split_seps_const_str_int(rt_ty, str_ref_ty, map_ty, rt_ty, map_ty) -> int_ty;
        split_seps_const_str_str(rt_ty, str_ref_ty, map_ty, rt_ty, map_ty) -> int_ty;
        patsplit_const_int_int(rt_ty, str_ref_ty, map_ty, rt_ty, map_ty) -> int_ty;
        patsplit_const_int_str(rt_ty, str_ref_ty, map_ty, rt_ty, map_ty) -> int_ty;
        patsplit_const_str_int(rt_ty, str_ref_ty, map_ty, rt_ty, map_ty) -> int_ty;
        patsplit_const_str_str(rt_ty, str_ref_ty, map_ty, rt_ty, map_ty) -> int_ty;
        match_arr_str(rt_ty, str_ref_ty, str_ref_ty, map_ty, str_ref_ty) -> int_ty;
        rand_float(rt_ty) -> float_ty;
        seed_rng(rt_ty, int_ty) -> int_ty;
        reseed_rng(rt_ty) -> int_ty;

        exit(rt_ty, int_ty);
        set_exit(rt_ty, int_ty, int_ty);
        exiting(rt_ty) -> int_ty;
        try_scope(int_ty) -> int_ty;
        stack_overflow(rt_ty, int_ty);
        trace_enter(rt_ty, int_ty);
        trace_leave(rt_ty);
        run_cmd(rt_ty, str_ref_ty) -> int_ty;
        run_cmd2(rt_ty, str_ref_ty) -> map_ty;
        print_all_stdout(rt_ty, pa_args_ty, int_ty);
        print_all_file(rt_ty, pa_args_ty, int_ty, str_ref_ty, int_ty);
        sprintf_impl(rt_ty, str_ref_ty, fmt_args_ty, fmt_tys_ty, int_ty) -> str_ty;
        printf_impl_file(rt_ty, str_ref_ty, fmt_args_ty, fmt_tys_ty, int_ty, str_ref_ty, int_ty);
        printf_impl_stdout(rt_ty, str_ref_ty, fmt_args_ty, fmt_tys_ty, int_ty);
        close_file(rt_ty, str_ref_ty) -> int_ty;
        fflush(rt_ty, str_ref_ty) -> int_ty;
        mod_by_zero(rt_ty, int_ty);
        div_by_zero(rt_ty, int_ty);
        int_overflow(rt_ty, int_ty);
        negative_bitwise(rt_ty, int_ty);
        read_err(rt_ty, str_ref_ty, int_ty) -> int_ty;
        read_err_stdin(rt_ty) -> int_ty;
        next_line(rt_ty, str_ref_ty, int_ty) -> str_ty;
        next_line_stdin(rt_ty) -> str_ty;
        next_line_stdin_fused(rt_ty);
        next_file(rt_ty);
        update_used_fields(rt_ty);
        set_fi_entry(rt_ty, int_ty, int_ty);
        uuid(str_ref_ty) -> str_ty;
        snowflake(int_ty) -> int_ty;
        ulid() -> str_ty;
        tsid() -> str_ty;
        whoami() -> str_ty;
        version() -> str_ty;
        os() -> str_ty;
        os_family() -> str_ty;
        arch() -> str_ty;
        pwd() -> str_ty;
        user_home() -> str_ty;
        local_ip() -> str_ty;
        systime() -> int_ty;
        systime_ms() -> int_ty;
        [ReadOnly] text_func(int_ty, str_ref_ty, str_ref_ty, str_ref_ty) -> str_ty;
        [ReadOnly] ord(str_ref_ty) -> int_ty;
        [ReadOnly] bar(float_ty, float_ty, float_ty, float_ty) -> str_ty;
        [ReadOnly] getenv(str_ref_ty, str_ref_ty) -> str_ty;
        [ReadOnly] mktime(str_ref_ty, int_ty, int_ty) -> int_ty;
        [ReadOnly] duration(str_ref_ty) -> int_ty;
        [ReadOnly] strptime(str_ref_ty, str_ref_ty, str_ref_ty) -> int_ty;
        [ReadOnly] uuid_extract_timestamp(str_ref_ty, int_ty) -> int_ty;
        [ReadOnly] date_add(int_ty, int_ty, str_ref_ty) -> int_ty;
        [ReadOnly] date_add_str(str_ref_ty, int_ty, str_ref_ty) -> int_ty;
        [ReadOnly] date_diff(str_ref_ty, int_ty, int_ty) -> int_ty;
        [ReadOnly] date_trunc(str_ref_ty, int_ty) -> int_ty;
        [ReadOnly] date_diff_str(str_ref_ty, str_ref_ty, str_ref_ty) -> int_ty;
        [ReadOnly] date_trunc_str(str_ref_ty, str_ref_ty) -> int_ty;
        [ReadOnly] to_iso8601(int_ty) -> str_ty;
        [ReadOnly] to_iso8601_str(str_ref_ty) -> str_ty;
        [ReadOnly] strftime(rt_ty, str_ref_ty, int_ty, int_ty, str_ref_ty) -> str_ty;
        [ReadOnly] mkbool(str_ref_ty) -> int_ty;
        [ReadOnly] mkpass(int_ty) -> str_ty;
        [ReadOnly] fend(str_ref_ty) -> str_ty;
        [ReadOnly] decimal(int_ty, str_ref_ty, str_ref_ty, str_ref_ty, str_ref_ty) -> str_ty;
        [ReadOnly] dec_cmp(str_ref_ty, str_ref_ty) -> int_ty;
        [ReadOnly] eval_int_context(str_ref_ty, map_ty) -> float_ty;
        [ReadOnly] eval_float_context(str_ref_ty, map_ty) -> float_ty;
        [ReadOnly] eval_context(str_ref_ty, map_ty) -> float_ty;
        [ReadOnly] eval(str_ref_ty) -> float_ty;
        [ReadOnly] trim(str_ref_ty, str_ref_ty) -> str_ty;
        [ReadOnly] strtonum(str_ref_ty) -> float_ty;
        [ReadOnly] awk_strtonum(str_ref_ty, int_ty) -> float_ty;
        [ReadOnly] not_strnum(str_ref_ty) -> int_ty;
        format_bytes(float_ty) -> str_ty;
        [ReadOnly] to_bytes(str_ref_ty) -> int_ty;
        [ReadOnly] starts_with(str_ref_ty, str_ref_ty) -> int_ty;
        [ReadOnly] ends_with(str_ref_ty, str_ref_ty) -> int_ty;
        [ReadOnly] text_contains(str_ref_ty, str_ref_ty) -> int_ty;
        [ReadOnly] eq_ignore_case(str_ref_ty, str_ref_ty) -> int_ty;
        [ReadOnly] capitalize(str_ref_ty) -> str_ty;
        [ReadOnly] uncapitalize(str_ref_ty) -> str_ty;
        [ReadOnly] camel_case(str_ref_ty) -> str_ty;
        [ReadOnly] kebab_case(str_ref_ty) -> str_ty;
        [ReadOnly] snake_case(str_ref_ty) -> str_ty;
        [ReadOnly] title_case(str_ref_ty) -> str_ty;
        [ReadOnly] pascal_case(str_ref_ty) -> str_ty;
        [ReadOnly] figlet(str_ref_ty) -> str_ty;
        [ReadOnly] mask(str_ref_ty) -> str_ty;
        [ReadOnly] repeat(str_ref_ty, int_ty) -> str_ty;
        [ReadOnly] wrap(str_ref_ty, int_ty) -> str_ty;
        [ReadOnly] default_if_empty(str_ref_ty, str_ref_ty) -> str_ty;
        [ReadOnly] append_if_missing(str_ref_ty, str_ref_ty) -> str_ty;
        [ReadOnly] prepend_if_missing(str_ref_ty, str_ref_ty) -> str_ty;
        [ReadOnly] remove_if_begin(str_ref_ty, str_ref_ty) -> str_ty;
        [ReadOnly] remove_if_end(str_ref_ty, str_ref_ty) -> str_ty;
        [ReadOnly] quote(str_ref_ty) -> str_ty;
        [ReadOnly] double_quote(str_ref_ty) -> str_ty;
        [ReadOnly] words(str_ref_ty) -> map_ty;
        [ReadOnly] lines(str_ref_ty) -> map_ty;
        [ReadOnly] truncate(str_ref_ty, int_ty, str_ref_ty) -> str_ty;
        [ReadOnly] pad_left(str_ref_ty, int_ty, str_ref_ty) -> str_ty;
        [ReadOnly] pad_right(str_ref_ty, int_ty, str_ref_ty) -> str_ty;
        [ReadOnly] pad_both(str_ref_ty, int_ty, str_ref_ty) -> str_ty;
        [ReadOnly] strcmp(str_ref_ty, str_ref_ty) -> int_ty;
        [ReadOnly] similar(str_ref_ty, str_ref_ty) -> float_ty;
        [ReadOnly] encode(str_ref_ty, str_ref_ty) -> str_ty;
        [ReadOnly] decode(str_ref_ty, str_ref_ty) -> str_ty;
        [ReadOnly] escape(str_ref_ty, str_ref_ty) -> str_ty;
        [ReadOnly] color(str_ref_ty, str_ref_ty) -> str_ty;
        [ReadOnly] digest(str_ref_ty, str_ref_ty) -> str_ty;
        [ReadOnly] hmac(str_ref_ty, str_ref_ty, str_ref_ty) -> str_ty;
        [ReadOnly] jwt(str_ref_ty, str_ref_ty, map_ty) -> str_ty;
        [ReadOnly] dejwt(str_ref_ty, str_ref_ty) -> map_ty;
        [ReadOnly] encrypt(str_ref_ty, str_ref_ty, str_ref_ty) -> str_ty;
        [ReadOnly] decrypt(str_ref_ty, str_ref_ty, str_ref_ty) -> str_ty;
        [ReadOnly] url(str_ref_ty) -> map_ty;
        [ReadOnly] parse(str_ref_ty,str_ref_ty) -> map_ty;
        [ReadOnly] rparse(str_ref_ty,str_ref_ty) -> map_ty;
        [ReadOnly] grok(str_ref_ty, str_ref_ty, str_ref_ty) -> map_ty;
        [ReadOnly] record(str_ref_ty) -> map_ty;
        [ReadOnly] message(str_ref_ty) -> map_ty;
        [ReadOnly] pairs(str_ref_ty, str_ref_ty, str_ref_ty) -> map_ty;
        [ReadOnly] semver(str_ref_ty) -> map_ty;
        [ReadOnly] path(str_ref_ty) -> map_ty;
        [ReadOnly] data_url(str_ref_ty) -> map_ty;
        [ReadOnly] datetime(str_ref_ty) -> map_ty;
        [ReadOnly] shlex(str_ref_ty) -> map_ty;
        [ReadOnly] tuple(str_ref_ty) -> map_ty;
        [ReadOnly] flags(str_ref_ty) -> map_ty;
        [ReadOnly] parse_array(str_ref_ty) -> map_ty;
        [ReadOnly] hex2rgb(str_ref_ty) -> map_ty;
        [ReadOnly] rgb2hex(int_ty, int_ty, int_ty) -> str_ty;
        [ReadOnly] variant(str_ref_ty) -> map_ty;
        [ReadOnly] func(str_ref_ty) -> map_ty;
        [ReadOnly] sqlite_query(str_ref_ty, str_ref_ty, map_ty) -> map_ty;
        [ReadOnly] sqlite_execute(str_ref_ty, str_ref_ty, map_ty) -> int_ty;
        [ReadOnly] mysql_query(str_ref_ty, str_ref_ty, map_ty) -> map_ty;
        [ReadOnly] mysql_execute(str_ref_ty, str_ref_ty, map_ty) -> int_ty;
        [ReadOnly] pg_query(str_ref_ty, str_ref_ty, map_ty) -> map_ty;
        [ReadOnly] pg_execute(str_ref_ty, str_ref_ty, map_ty) -> int_ty;
        [ReadOnly] http_get(str_ref_ty, map_ty) -> map_ty;
        [ReadOnly] http_post(str_ref_ty, map_ty, str_ref_ty) -> map_ty;
        send_mail(str_ref_ty, str_ref_ty, str_ref_ty, str_ref_ty, str_ref_ty);
        [ReadOnly] s3_get(str_ref_ty, str_ref_ty) -> str_ty;
        [ReadOnly] s3_put(str_ref_ty, str_ref_ty, str_ref_ty) -> str_ty;
        [ReadOnly] kv_get(str_ref_ty, str_ref_ty) -> str_ty;
        kv_put(str_ref_ty, str_ref_ty, str_ref_ty);
        kv_delete(str_ref_ty, str_ref_ty);
        kv_clear(str_ref_ty);
        [ReadOnly] read_all(str_ref_ty) -> str_ty;
        write_all(str_ref_ty, str_ref_ty);
        [ReadOnly] read_config(str_ref_ty) -> map_ty;
        log_debug(rt_ty, str_ref_ty);
        log_info(rt_ty, str_ref_ty);
        log_warn(rt_ty, str_ref_ty);
        log_error(rt_ty, str_ref_ty);
        publish(str_ref_ty, str_ref_ty);
        bf_insert(str_ref_ty, str_ref_ty);
        [ReadOnly] bf_contains(str_ref_ty, str_ref_ty) -> int_ty;
        [ReadOnly] bf_icontains(str_ref_ty, str_ref_ty) -> int_ty;
        [ReadOnly] fake(str_ref_ty, str_ref_ty) -> str_ty;
        jev(str_ref_ty, str_ref_ty, float_ty) -> int_ty;
        jev_prob(str_ref_ty, str_ref_ty) -> float_ty;
        jev_choice(str_ref_ty, str_ref_ty, str_ref_ty) -> str_ty;
        jev_score(str_ref_ty, str_ref_ty, str_ref_ty) -> float_ty;
        [ReadOnly] from_json(str_ref_ty) -> map_ty;
        [ReadOnly] json_flatten(str_ref_ty) -> map_ty;
        [ReadOnly] map_int_int_to_strs(map_ty) -> map_ty;
        [ReadOnly] map_int_float_to_strs(map_ty) -> map_ty;
        [ReadOnly] map_str_int_to_strs(map_ty) -> map_ty;
        [ReadOnly] map_str_float_to_strs(map_ty) -> map_ty;
        [ReadOnly] map_int_int_to_json(map_ty) -> str_ty;
        [ReadOnly] map_int_float_to_json(map_ty) -> str_ty;
        [ReadOnly] map_int_str_to_json(map_ty) -> str_ty;
        [ReadOnly] map_str_int_to_json(map_ty) -> str_ty;
        [ReadOnly] map_str_float_to_json(map_ty) -> str_ty;
        [ReadOnly] map_str_str_to_json(map_ty) -> str_ty;
        [ReadOnly] str_to_json(str_ref_ty) -> str_ty;
        [ReadOnly] int_to_json(int_ty) -> str_ty;
        [ReadOnly] float_to_json(float_ty) -> str_ty;
        [ReadOnly] null_to_json() -> str_ty;
        [ReadOnly] json_value(str_ref_ty, str_ref_ty) -> str_ty;
        [ReadOnly] json_has(str_ref_ty, str_ref_ty) -> int_ty;
        [ReadOnly] json_get(str_ref_ty, str_ref_ty) -> str_ty;
        [ReadOnly] json_set(str_ref_ty, str_ref_ty, str_ref_ty) -> str_ty;
        [ReadOnly] json_del(str_ref_ty, str_ref_ty) -> str_ty;
        [ReadOnly] json_query(str_ref_ty, str_ref_ty) -> map_ty;
        [ReadOnly] html_value(str_ref_ty, str_ref_ty) -> str_ty;
        [ReadOnly] html_query(str_ref_ty, str_ref_ty) -> map_ty;
        [ReadOnly] xml_value(str_ref_ty, str_ref_ty) -> str_ty;
        [ReadOnly] xml_query(str_ref_ty, str_ref_ty) -> map_ty;
        dump_map_int_int(map_ty);
        dump_map_int_float(map_ty);
        dump_map_int_str(map_ty);
        dump_map_str_int(map_ty);
        dump_map_str_float(map_ty);
        dump_map_str_str(map_ty);
        dump_str(str_ref_ty);
        dump_int(int_ty);
        dump_float(float_ty);
        dump_null();
        asort_intint_intint(rt_ty, map_ty, map_ty, int_ty, str_ref_ty) -> int_ty;
        asort_intint_strint(rt_ty, map_ty, map_ty, int_ty, str_ref_ty) -> int_ty;
        asort_strint_intint(rt_ty, map_ty, map_ty, int_ty, str_ref_ty) -> int_ty;
        asort_strint_strint(rt_ty, map_ty, map_ty, int_ty, str_ref_ty) -> int_ty;
        asort_intfloat_intfloat(rt_ty, map_ty, map_ty, int_ty, str_ref_ty) -> int_ty;
        asort_intfloat_strfloat(rt_ty, map_ty, map_ty, int_ty, str_ref_ty) -> int_ty;
        asort_strfloat_intfloat(rt_ty, map_ty, map_ty, int_ty, str_ref_ty) -> int_ty;
        asort_strfloat_strfloat(rt_ty, map_ty, map_ty, int_ty, str_ref_ty) -> int_ty;
        asort_intstr_intstr(rt_ty, map_ty, map_ty, int_ty, str_ref_ty) -> int_ty;
        asort_intstr_strstr(rt_ty, map_ty, map_ty, int_ty, str_ref_ty) -> int_ty;
        asort_strstr_intstr(rt_ty, map_ty, map_ty, int_ty, str_ref_ty) -> int_ty;
        asort_strstr_strstr(rt_ty, map_ty, map_ty, int_ty, str_ref_ty) -> int_ty;
        asorti_intint_intstr(rt_ty, map_ty, map_ty, str_ref_ty) -> int_ty;
        asorti_intint_strstr(rt_ty, map_ty, map_ty, str_ref_ty) -> int_ty;
        asorti_intfloat_intstr(rt_ty, map_ty, map_ty, str_ref_ty) -> int_ty;
        asorti_intfloat_strstr(rt_ty, map_ty, map_ty, str_ref_ty) -> int_ty;
        asorti_intstr_intstr(rt_ty, map_ty, map_ty, str_ref_ty) -> int_ty;
        asorti_intstr_strstr(rt_ty, map_ty, map_ty, str_ref_ty) -> int_ty;
        asorti_strint_intstr(rt_ty, map_ty, map_ty, str_ref_ty) -> int_ty;
        asorti_strint_strstr(rt_ty, map_ty, map_ty, str_ref_ty) -> int_ty;
        asorti_strfloat_intstr(rt_ty, map_ty, map_ty, str_ref_ty) -> int_ty;
        asorti_strfloat_strstr(rt_ty, map_ty, map_ty, str_ref_ty) -> int_ty;
        asorti_strstr_intstr(rt_ty, map_ty, map_ty, str_ref_ty) -> int_ty;
        asorti_strstr_strstr(rt_ty, map_ty, map_ty, str_ref_ty) -> int_ty;
        [ReadOnly] map_int_int_join(map_ty, str_ref_ty) -> str_ty;
        [ReadOnly] map_int_float_join(map_ty, str_ref_ty) -> str_ty;
        [ReadOnly] map_int_str_join(map_ty, str_ref_ty) -> str_ty;
        [ReadOnly] map_int_int_max(map_ty) -> int_ty;
        [ReadOnly] map_int_float_max(map_ty) -> float_ty;
        [ReadOnly] map_int_int_min(map_ty) -> int_ty;
        [ReadOnly] map_int_float_min(map_ty) -> float_ty;
        map_int_int_sum(rt_ty, map_ty) -> int_ty;
        [ReadOnly] map_int_float_sum(map_ty) -> float_ty;
        [ReadOnly] array_stat_int_int(map_ty, int_ty, float_ty) -> float_ty;
        [ReadOnly] count_distinct_int_int(map_ty) -> int_ty;
        [ReadOnly] top_int_int(map_ty, int_ty) -> map_ty;
        [ReadOnly] arg_ext_int_int(map_ty, int_ty) -> str_ty;
        [ReadOnly] array_stat_int_float(map_ty, int_ty, float_ty) -> float_ty;
        [ReadOnly] count_distinct_int_float(map_ty) -> int_ty;
        [ReadOnly] top_int_float(map_ty, int_ty) -> map_ty;
        [ReadOnly] arg_ext_int_float(map_ty, int_ty) -> str_ty;
        [ReadOnly] array_stat_int_str(map_ty, int_ty, float_ty) -> float_ty;
        [ReadOnly] count_distinct_int_str(map_ty) -> int_ty;
        [ReadOnly] top_int_str(map_ty, int_ty) -> map_ty;
        [ReadOnly] arg_ext_int_str(map_ty, int_ty) -> str_ty;
        [ReadOnly] array_stat_str_int(map_ty, int_ty, float_ty) -> float_ty;
        [ReadOnly] count_distinct_str_int(map_ty) -> int_ty;
        [ReadOnly] top_str_int(map_ty, int_ty) -> map_ty;
        [ReadOnly] arg_ext_str_int(map_ty, int_ty) -> str_ty;
        [ReadOnly] array_stat_str_float(map_ty, int_ty, float_ty) -> float_ty;
        [ReadOnly] count_distinct_str_float(map_ty) -> int_ty;
        [ReadOnly] top_str_float(map_ty, int_ty) -> map_ty;
        [ReadOnly] arg_ext_str_float(map_ty, int_ty) -> str_ty;
        [ReadOnly] array_stat_str_str(map_ty, int_ty, float_ty) -> float_ty;
        [ReadOnly] count_distinct_str_str(map_ty) -> int_ty;
        [ReadOnly] top_str_str(map_ty, int_ty) -> map_ty;
        [ReadOnly] arg_ext_str_str(map_ty, int_ty) -> str_ty;
        [ReadOnly] map_int_float_mean(map_ty) -> float_ty;
        [ReadOnly] from_csv(str_ref_ty) -> map_ty;
        [ReadOnly] map_int_int_to_csv(map_ty) -> str_ty;
        [ReadOnly] map_int_float_to_csv(map_ty) -> str_ty;
        [ReadOnly] map_int_str_to_csv(map_ty) -> str_ty;
        [ReadOnly] min(pa_args_ty, int_ty) -> str_ty;
        [ReadOnly] max(pa_args_ty, int_ty) -> str_ty;
        [ReadOnly] bucket(float_ty, iter_int_ty, int_ty) -> int_ty;
        [ReadOnly] row_hash(pa_args_ty, int_ty) -> int_ty;
        // DataFrames: the registry of tables changes, so none of these is ReadOnly.
        df_call_str(rt_ty, int_ty, pa_args_ty, int_ty) -> str_ty;
        df_call_int(rt_ty, int_ty, pa_args_ty, int_ty) -> int_ty;
        df_columns(str_ref_ty, map_ty) -> int_ty;
        df_col(str_ref_ty, str_ref_ty, map_ty) -> int_ty;
        df_row(str_ref_ty, str_ref_ty, map_ty) -> int_ty;
        df_to_map(str_ref_ty, str_ref_ty, str_ref_ty, map_ty) -> int_ty;
        df_from_array(map_ty, str_ref_ty) -> str_ty;
        [ReadOnly] seq(float_ty,float_ty,float_ty) -> map_ty;
        [ReadOnly] uniq(map_ty, str_ref_ty) -> map_ty;
        [ReadOnly] uniq_int(map_ty, str_ref_ty) -> map_ty;
        [ReadOnly] uniq_float(map_ty, str_ref_ty) -> map_ty;
        [ReadOnly] type_of_array() -> str_ty;
        [ReadOnly] type_of_number() -> str_ty;
        // Not ReadOnly: a DataFrame handle is "dataframe" until the table is freed.
        type_of_string(str_ref_ty) -> str_ty;
        type_of_strnum(str_ref_ty) -> str_ty;
        [ReadOnly] type_of_unassigned() -> str_ty;
        [ReadOnly] is_array_true() -> int_ty;
        [ReadOnly] is_array_false() -> int_ty;
        [ReadOnly] is_int_true() -> int_ty;
        [ReadOnly] is_int_false() -> int_ty;
        [ReadOnly] is_str_int(str_ref_ty) -> int_ty;
        [ReadOnly] is_num_true() -> int_ty;
        [ReadOnly] is_num_false() -> int_ty;
        [ReadOnly] is_str_num(str_ref_ty) -> int_ty;
        [ReadOnly] is_format(str_ref_ty, str_ref_ty) -> int_ty;
        [ReadOnly] is_null(str_ref_ty) -> int_ty;
        // TODO: we are no longer relying on avoiding collisions with exisint library symbols
        // (everything in this module was one no_mangle); we should look into removing the _frawk
        // prefix.

        // Floating-point functions. Note that aside from the last two operations, the LLVM backend
        // uses intrinsics for these, whereas we use standard functions here instead.
        [ReadOnly, ArgmemOnly] _frawk_fprem(float_ty, float_ty) -> float_ty;
        [ReadOnly, ArgmemOnly] _frawk_pow(float_ty, float_ty) -> float_ty;
        [ReadOnly, ArgmemOnly] _frawk_atan(float_ty) -> float_ty;
        [ReadOnly, ArgmemOnly] _frawk_cos(float_ty) -> float_ty;
        [ReadOnly, ArgmemOnly] _frawk_sin(float_ty) -> float_ty;
        [ReadOnly, ArgmemOnly] _frawk_tan(float_ty) -> float_ty;
        [ReadOnly, ArgmemOnly] _frawk_asin(float_ty) -> float_ty;
        [ReadOnly, ArgmemOnly] _frawk_acos(float_ty) -> float_ty;
        [ReadOnly, ArgmemOnly] _frawk_sign(float_ty) -> float_ty;
        [ReadOnly, ArgmemOnly] _frawk_log(float_ty) -> float_ty;
        [ReadOnly, ArgmemOnly] _frawk_log2(float_ty) -> float_ty;
        [ReadOnly, ArgmemOnly] _frawk_log10(float_ty) -> float_ty;
        [ReadOnly, ArgmemOnly] _frawk_exp(float_ty) -> float_ty;
        [ReadOnly, ArgmemOnly] _frawk_abs(float_ty) -> float_ty;
        [ReadOnly, ArgmemOnly] _frawk_ceil(float_ty) -> float_ty;
        [ReadOnly, ArgmemOnly] _frawk_floor(float_ty) -> float_ty;
        [ReadOnly, ArgmemOnly] _frawk_round(float_ty, float_ty) -> float_ty;
        [ReadOnly, ArgmemOnly] _frawk_atan2(float_ty, float_ty) -> float_ty;
        [ReadOnly, ArgmemOnly] _frawk_intdiv0(float_ty, float_ty) -> float_ty;

        load_var_str(rt_ty, int_ty) -> str_ty;
        store_var_str(rt_ty, int_ty, str_ref_ty);
        [ReadOnly] load_var_int(rt_ty, int_ty) -> int_ty;
        store_var_int(rt_ty, int_ty, int_ty);
        [ReadOnly] load_var_intmap(rt_ty, int_ty) -> map_ty;
        store_var_intmap(rt_ty, int_ty, map_ty);
        [ReadOnly] load_var_strmap(rt_ty, int_ty) -> map_ty;
        store_var_strmap(rt_ty, int_ty, map_ty);
        [ReadOnly] load_var_strstrmap(rt_ty, int_ty) -> map_ty;
        store_var_strstrmap(rt_ty, int_ty, map_ty);

        [ReadOnly] str_lt(str_ref_ty, str_ref_ty) -> int_ty;
        [ReadOnly] cmp_str_str(str_ref_ty, str_ref_ty, int_ty) -> int_ty;
        [ReadOnly] cmp_str_num(str_ref_ty, float_ty, int_ty) -> int_ty;
        [ReadOnly] str_gt(str_ref_ty, str_ref_ty) -> int_ty;
        [ReadOnly] str_lte(str_ref_ty, str_ref_ty) -> int_ty;
        [ReadOnly] str_gte(str_ref_ty, str_ref_ty) -> int_ty;
        [ReadOnly] str_eq(str_ref_ty, str_ref_ty) -> int_ty;

        drop_iter_int(iter_int_ty, int_ty);
        drop_iter_str(iter_str_ty, int_ty);

        alloc_intint() -> map_ty;
        iter_intint(rt_ty, map_ty) -> iter_int_ty;
        [ReadOnly] len_intint(map_ty) -> int_ty;
        [ReadOnly] lookup_intint(map_ty, int_ty) -> int_ty;
        [ReadOnly] contains_intint(map_ty, int_ty) -> int_ty;
        insert_intint(map_ty, int_ty, int_ty);
        delete_intint(map_ty, int_ty);
        clear_intint(map_ty);
        drop_intint(map_ty);
        inc_int_intint(map_ty, int_ty, int_ty) -> int_ty;
        inc_float_intint(map_ty, int_ty, float_ty) -> int_ty;

        alloc_intfloat() -> map_ty;
        iter_intfloat(rt_ty, map_ty) -> iter_int_ty;
        [ReadOnly] len_intfloat(map_ty) -> int_ty;
        [ReadOnly] lookup_intfloat(map_ty, int_ty) -> float_ty;
        [ReadOnly] contains_intfloat(map_ty, int_ty) -> int_ty;
        insert_intfloat(map_ty, int_ty, float_ty);
        delete_intfloat(map_ty, int_ty);
        clear_intfloat(map_ty);
        drop_intfloat(map_ty);
        inc_int_intfloat(map_ty, int_ty, int_ty) -> float_ty;
        inc_float_intfloat(map_ty, int_ty, float_ty) -> float_ty;

        alloc_intstr() -> map_ty;
        iter_intstr(rt_ty, map_ty) -> iter_int_ty;
        [ReadOnly] len_intstr(map_ty) -> int_ty;
        [ReadOnly] lookup_intstr(map_ty, int_ty) -> str_ty;
        [ReadOnly] contains_intstr(map_ty, int_ty) -> int_ty;
        insert_intstr(map_ty, int_ty, str_ref_ty);
        delete_intstr(map_ty, int_ty);
        clear_intstr(map_ty);
        drop_intstr(map_ty);
        inc_int_intstr(map_ty, int_ty, int_ty) -> str_ty;
        inc_float_intstr(map_ty, int_ty, float_ty) -> str_ty;

        alloc_strint() -> map_ty;
        iter_strint(rt_ty, map_ty) -> iter_str_ty;
        [ReadOnly] len_strint(map_ty) -> int_ty;
        [ReadOnly] lookup_strint(map_ty, str_ref_ty) -> int_ty;
        [ReadOnly] contains_strint(map_ty, str_ref_ty) -> int_ty;
        insert_strint(map_ty, str_ref_ty, int_ty);
        delete_strint(map_ty, str_ref_ty);
        clear_strint(map_ty);
        drop_strint(map_ty);
        inc_int_strint(map_ty, str_ref_ty, int_ty) -> int_ty;
        inc_float_strint(map_ty, str_ref_ty, float_ty) -> int_ty;

        alloc_strfloat() -> map_ty;
        iter_strfloat(rt_ty, map_ty) -> iter_str_ty;
        [ReadOnly] len_strfloat(map_ty) -> int_ty;
        [ReadOnly] lookup_strfloat(map_ty, str_ref_ty) -> float_ty;
        [ReadOnly] contains_strfloat(map_ty, str_ref_ty) -> int_ty;
        insert_strfloat(map_ty, str_ref_ty, float_ty);
        delete_strfloat(map_ty, str_ref_ty);
        clear_strfloat(map_ty);
        drop_strfloat(map_ty);
        inc_int_strfloat(map_ty, str_ref_ty, int_ty) -> float_ty;
        inc_float_strfloat(map_ty, str_ref_ty, float_ty) -> float_ty;

        alloc_strstr() -> map_ty;
        iter_strstr(rt_ty, map_ty) -> iter_str_ty;
        [ReadOnly] len_strstr(map_ty) -> int_ty;
        [ReadOnly] lookup_strstr(map_ty, str_ref_ty) -> str_ty;
        [ReadOnly] contains_strstr(map_ty, str_ref_ty) -> int_ty;
        insert_strstr(map_ty, str_ref_ty, str_ref_ty);
        delete_strstr(map_ty, str_ref_ty);
        clear_strstr(map_ty);
        drop_strstr(map_ty);
        inc_int_strstr(map_ty, str_ref_ty, int_ty) -> str_ty;
        inc_float_strstr(map_ty, str_ref_ty, float_ty) -> str_ty;

        load_slot_int(rt_ty, int_ty) -> int_ty;
        load_slot_float(rt_ty, int_ty) -> float_ty;
        load_slot_str(rt_ty, int_ty) -> str_ty;
        load_slot_intint(rt_ty, int_ty) -> map_ty;
        load_slot_intfloat(rt_ty, int_ty) -> map_ty;
        load_slot_intstr(rt_ty, int_ty) -> map_ty;
        load_slot_strint(rt_ty, int_ty) -> map_ty;
        load_slot_strfloat(rt_ty, int_ty) -> map_ty;
        load_slot_strstr(rt_ty, int_ty) -> map_ty;

        store_slot_int(rt_ty, int_ty, int_ty);
        store_slot_float(rt_ty, int_ty, float_ty);
        store_slot_str(rt_ty, int_ty, str_ref_ty);
        store_slot_intint(rt_ty, int_ty, map_ty);
        store_slot_intfloat(rt_ty, int_ty, map_ty);
        store_slot_intstr(rt_ty, int_ty, map_ty);
        store_slot_strint(rt_ty, int_ty, map_ty);
        store_slot_strfloat(rt_ty, int_ty, map_ty);
        store_slot_strstr(rt_ty, int_ty, map_ty);
    }
    Ok(())
}

macro_rules! fail {
    ($rt:expr, $($es:expr),+) => {{
        #[cfg(test)]
        {
            eprintln_ignore!("{}", $crate::common::fatal_message(&format!($($es),*)));
            panic!("failure in runtime")
        }
        #[cfg(not(test))]
        {
            let msg = format!($($es),*);
            // Output printed before the error appears before the error message.
            let rt = &mut *($rt as *mut Runtime);
            let _ = rt.core.write_files.flush_stdout();
            if rt.should_report() {
                eprintln_ignore!("{}", rt.error_message(&msg));
            }
            // fatal errors exit with code 2, as in gawk
            exit!($rt, 2)
        }
    }}
}

macro_rules! try_abort {
    ($rt:expr, $e:expr, $msg:expr) => {
        match $e {
            Ok(res) => res,
            // The name of the intrinsic is only useful to debug zawk itself.
            Err(e) if $crate::common::debug_errors() => fail!($rt, concat!($msg, " {}"), e),
            Err(e) => fail!($rt, "{}", e),
        }
    };
    ($rt:expr, $e:expr) => {
        try_abort!($rt, $e, "")
    };
}

// Like `try_abort`, but input errors that are gawk-style fatal errors (e.g. an input file that
// cannot be opened) are reported as they are: `zawk: fatal: cannot open file ...`.
macro_rules! try_abort_input {
    ($rt:expr, $e:expr, $msg:expr) => {
        match $e {
            Ok(res) => res,
            Err(e) if e.is_fatal() => {
                #[cfg(test)]
                {
                    panic!("zawk: {}", e)
                }
                #[cfg(not(test))]
                {
                    let rt = &mut *($rt as *mut Runtime);
                    let _ = rt.core.write_files.flush_stdout();
                    if rt.should_report() {
                        eprintln_ignore!("zawk: {}", e);
                    }
                    exit!($rt, 2)
                }
            }
            // Reading the next record is not part of any statement.
            Err(e) if $crate::common::debug_errors() => {
                (*($rt as *mut Runtime)).site = 0;
                fail!($rt, concat!($msg, " {}"), e)
            }
            Err(e) => {
                (*($rt as *mut Runtime)).site = 0;
                fail!($rt, "{}", e)
            }
        }
    };
}

// we use a "silent" abort for write errors to play nicely with unix tools like "head" which
// deliberately close pipes prematurely.
macro_rules! try_silent_abort {
    ($rt:expr, $e:expr) => {
        match $e {
            Ok(res) => res,
            Err(_) => exit!($rt),
        }
    };
}

macro_rules! exit {
    ($runtime:expr) => {
        exit!($runtime, 0)
    };
    ($runtime:expr, $code:expr) => {{
        // XXX: revisit if this is undefined behavior having &mut Runtime in scope even if it is
        // not used after the call to drop_in_place.
        let rt_raw = $runtime as *mut Runtime;
        let rt = &mut *rt_raw;
        let code = $code;
        // Tearing down the runtime may panic (e.g. while flushing output). That panic must not
        // reach this runtime again through `fail_current_runtime`: it is being dropped.
        $crate::codegen::intrinsics::set_current_runtime(std::ptr::null_mut());
        if rt.concurrent {
            // With `--keep-order`, hand over the output of the chunk being processed before the
            // main thread may write what is left.
            runtime::writers::ordered::leave();
            let pid = rt.core.vars.pid;
            // Recorded before `drop_in_place` sends this worker's result, so the main thread sees
            // it once it has received every result.
            rt.cancel_signal.abort(code);
            std::ptr::drop_in_place(rt_raw);
            if pid == 1 {
                // We are the main thread. Drop on `rt` should have waited for other threads to exit.
                // All that's left is for us to abort.
                std::process::exit(runtime::writers::exit_code(code))
            } else {
                // Block forever. Let the main thread exit.
                let n = Notification::default();
                n.wait();
                unreachable!()
            }
        } else {
            std::ptr::drop_in_place(rt_raw);
            std::process::exit(runtime::writers::exit_code(code))
        }
    }};
}

macro_rules! with_input {
    ($inp:expr, |$p:pat_param| $body:expr) => {
        match $inp {
            $crate::codegen::intrinsics::InputData::V1($p) => $body,
            $crate::codegen::intrinsics::InputData::V2($p) => $body,
            $crate::codegen::intrinsics::InputData::V3($p) => $body,
            $crate::codegen::intrinsics::InputData::V4($p) => $body,
            $crate::codegen::intrinsics::InputData::V5($p) => $body,
            $crate::codegen::intrinsics::InputData::V6($p) => $body,
            $crate::codegen::intrinsics::InputData::V7($p) => $body,
            $crate::codegen::intrinsics::InputData::V8($p) => $body,
            $crate::codegen::intrinsics::InputData::V9($p) => $body,
        }
    };
}

thread_local! {
    /// The runtime currently executing generated code on this thread. Set by
    /// [`crate::codegen::MainFunction::invoke`]; used to shut down cleanly when an intrinsic
    /// panics.
    static CURRENT_RUNTIME: std::cell::Cell<*mut c_void> =
        const { std::cell::Cell::new(std::ptr::null_mut()) };
}

/// Install `rt` as the current runtime for this thread, returning the previous value.
pub(crate) fn set_current_runtime(rt: *mut c_void) -> *mut c_void {
    CURRENT_RUNTIME.with(|c| c.replace(rt))
}

/// Run the body of an intrinsic, converting any panic into a runtime failure.
///
/// Panics cannot unwind across `extern "C"` boundaries (they abort the process, losing any
/// buffered output). Instead we catch them here and go through the usual `fail!` path, which
/// flushes output and exits with a non-zero status.
#[inline(always)]
fn guard_panic<R>(name: &'static str, f: impl FnOnce() -> R) -> R {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(res) => res,
        Err(payload) => unsafe { intrinsic_panicked(name, payload) },
    }
}

#[cold]
#[inline(never)]
unsafe fn intrinsic_panicked(name: &'static str, payload: Box<dyn std::any::Any + Send>) -> ! {
    let msg = if let Some(s) = payload.downcast_ref::<&str>() {
        s.to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic".to_string()
    };
    fail_current_runtime(&format!("panic in function `{}`: {}", name, msg))
}

/// Unwrap the result of a runtime function, or fail with its error for intrinsics that are not
/// passed the runtime.
fn or_fail<T>(res: Result<T>) -> T {
    match res {
        Ok(res) => res,
        Err(e) => unsafe { fail_current_runtime(&e.to_string()) },
    }
}

/// Fail with `msg` through the runtime currently executing generated code, if there is one.
#[cold]
#[inline(never)]
unsafe fn fail_current_runtime(msg: &str) -> ! {
    let rt = CURRENT_RUNTIME.with(|c| c.replace(std::ptr::null_mut()));
    if rt.is_null() {
        eprintln_ignore!("{}", crate::common::fatal_message(msg));
        std::process::exit(2)
    }
    fail!(rt, "{}", msg)
}

pub(crate) type InputTuple<LR> = (<LR as LineReader>::Line, FileRead<LR>);

pub(crate) enum InputData {
    V1(InputTuple<CSVReader<Box<dyn ChunkProducer<Chunk = OffsetChunk>>>>),
    V2(InputTuple<ByteReader<Box<dyn ChunkProducer<Chunk = OffsetChunk<WhitespaceOffsets>>>>>),
    V3(InputTuple<ByteReader<Box<dyn ChunkProducer<Chunk = OffsetChunk>>>>),
    V4(InputTuple<ChainedReader<RegexSplitter<Box<dyn io::Read + Send>>>>),
    V5(InputTuple<JsonlReader>),
    V6(InputTuple<MessageReader<RegexSplitter<Box<dyn io::Read + Send>>>>),
    V7(InputTuple<MessageReader<CSVReader<Box<dyn ChunkProducer<Chunk = OffsetChunk>>>>>),
    V8(InputTuple<MessageReader<JsonlReader>>),
    V9(InputTuple<GrokReader>),
}

/// A deferred constructor for a worker thread's input, see [`InputData::worker_inputs`].
pub(crate) type WorkerInput = Box<dyn FnOnce() -> Option<InputData> + Send>;

impl InputData {
    /// Request up to `n` handles to the main input for worker threads. The concrete reader type
    /// is erased here so that callers need not be instantiated once per `InputData` variant.
    pub(crate) fn worker_inputs(&self, n: usize) -> Vec<WorkerInput> {
        with_input!(self, |(_, read_files)| read_files
            .try_resize(n)
            .into_iter()
            .map(|r| Box::new(move || r().map(InputData::from)) as WorkerInput)
            .collect())
    }

    pub(crate) fn inputs_mut(&mut self) -> &mut crate::runtime::Inputs {
        with_input!(self, |(_, read_files)| &mut read_files.inputs)
    }
}

pub(crate) trait IntoRuntime {
    fn into_runtime<'a>(
        self,
        ff: impl runtime::writers::FileFactory,
        used_fields: &FieldSet,
        named_columns: Option<Vec<&[u8]>>,
        cancel_signal: CancelSignal,
    ) -> Runtime<'a>;
}

macro_rules! impl_into_runtime {
    ($ty:ty, $var:tt) => {
        impl IntoRuntime for $ty {
            fn into_runtime<'a>(
                self,
                ff: impl runtime::writers::FileFactory,
                used_fields: &FieldSet,
                named_columns: Option<Vec<&[u8]>>,
                cancel_signal: CancelSignal,
            ) -> Runtime<'a> {
                let mut core = crate::interp::Core::new(ff);
                core.cancel_signal = cancel_signal.clone();
                Runtime {
                    concurrent: false,
                    input_data: InputData::$var((
                        Default::default(),
                        FileRead::new(self, used_fields.clone(), named_columns),
                    )),
                    core,
                    cleanup: Cleanup::null(),
                    site: 0,
                    stack_limit: crate::common::stack_limit(),
                    calls: Vec::new(),
                    cancel_signal,
                }
            }
        }

        impl From<FileRead<$ty>> for InputData {
            fn from(v: FileRead<$ty>) -> InputData {
                InputData::$var((Default::default(), v))
            }
        }
    };
}

impl_into_runtime!(CSVReader<Box<dyn ChunkProducer<Chunk = OffsetChunk>>>, V1);
impl_into_runtime!(
    ByteReader<Box<dyn ChunkProducer<Chunk = OffsetChunk<WhitespaceOffsets>>>>,
    V2
);
impl_into_runtime!(ByteReader<Box<dyn ChunkProducer<Chunk = OffsetChunk>>>, V3);
impl_into_runtime!(ChainedReader<RegexSplitter<Box<dyn io::Read + Send>>>, V4);
impl_into_runtime!(JsonlReader, V5);
impl_into_runtime!(MessageReader<RegexSplitter<Box<dyn io::Read + Send>>>, V6);
impl_into_runtime!(
    MessageReader<CSVReader<Box<dyn ChunkProducer<Chunk = OffsetChunk>>>>,
    V7
);
impl_into_runtime!(MessageReader<JsonlReader>, V8);
impl_into_runtime!(GrokReader, V9);

pub(crate) struct Runtime<'a> {
    pub(crate) core: crate::interp::Core<'a>,
    pub(crate) input_data: InputData,
    #[allow(unused)]
    pub(crate) concurrent: bool,
    pub(crate) cancel_signal: CancelSignal,
    pub(crate) cleanup: Cleanup<Self>,
    // Where the program is (see `parsing::site_of`). Generated code stores it ahead of anything that
    // can fail.
    pub(crate) site: u32,
    // Lowest stack address that user-defined function calls may reach on the thread running this
    // runtime (see `common::stack_limit`); 0 means no limit. Generated code compares the stack
    // pointer with it before each call.
    pub(crate) stack_limit: usize,
    // The functions being run and the location of their calls, with `ZAWK_BACKTRACE` set.
    pub(crate) calls: Vec<CallFrame>,
}

impl<'a> Runtime<'a> {
    /// Whether this runtime should print its fatal error: in parallel mode only the first worker
    /// to fail does, the others exit silently.
    #[cold]
    #[cfg_attr(test, allow(dead_code))]
    fn should_report(&self) -> bool {
        !self.concurrent || self.cancel_signal.claim_report()
    }

    /// The message of a fatal error at the current location.
    #[cold]
    #[cfg_attr(test, allow(dead_code))]
    fn error_message(&self, msg: &str) -> String {
        // Each function has reached the location of the call of the next one.
        let sites = self.calls.iter().skip(1).map(|call| call.site);
        let calls: Vec<CallFrame> = self
            .calls
            .iter()
            .zip(sites.chain(std::iter::once(self.site)))
            .map(|(call, site)| CallFrame {
                func: call.func,
                site,
            })
            .collect();
        render_runtime_error(msg, self.site, &calls, self.core.worker_input())
    }

    /// The record this thread of a parallel program read last, see
    /// `interp::Core::last_record_pos`.
    pub(crate) fn last_record(&mut self) -> Option<(crate::interp::RecordPos, String)> {
        let pos = self.core.last_record_pos()?;
        let text = with_input!(&mut self.input_data, |(line, _)| {
            line.get_col(
                0,
                &self.core.vars.split_fs,
                &self.core.vars.ofs,
                &mut self.core.regexes,
            )
        })
        .map(|s| s.to_string())
        .unwrap_or_default();
        Some((pos, text))
    }

    /// After the results of the workers are combined: `$0` (and so the fields and `NF`) in END
    /// is the record a serial run reads last, not the one this thread did.
    pub(crate) fn restore_last_record(&mut self) {
        if let Some(text) = self.core.take_last_record() {
            let s = Str::from(text);
            // Assigning `$0` does not fail.
            let _ = with_input!(&mut self.input_data, |(line, _)| line.set_col(
                0,
                &s,
                &self.core.vars.split_fs,
                &mut self.core.regexes,
            ));
        }
    }

    /// See `LineReader::file_version`.
    pub(crate) fn stdin_file_version(&mut self) -> u32 {
        with_input!(&mut self.input_data, |(_, read_files)| {
            read_files.stdin_file_version()
        })
    }

    fn reset_file_vars(&mut self) {
        self.core.vars.fnr = 0;
        self.core.vars.filename = with_input!(&mut self.input_data, |(_, read_files)| {
            read_files.stdin_filename().upcast()
        });
        self.core.file_version = self.stdin_file_version();
        self.core.vars.load_message();
    }
}

impl<'a> Drop for Runtime<'a> {
    fn drop(&mut self) {
        mem::replace(&mut self.cleanup, Cleanup::null()).invoke(self);
    }
}

pub(crate) unsafe extern "C" fn exit(runtime: *mut c_void, code: Int) {
    guard_panic(stringify!(exit), || {
        exit!(runtime, code as i32);
    })
}

pub(crate) unsafe extern "C" fn set_exit(runtime: *mut c_void, code: Int, keep: Int) {
    let runtime = &mut *(runtime as *mut Runtime);
    runtime.core.set_exit(code, keep != 0);
}

pub(crate) unsafe extern "C" fn exiting(runtime: *mut c_void) -> Int {
    let runtime = &*(runtime as *const Runtime);
    runtime.core.exiting as Int
}

pub(crate) unsafe extern "C" fn try_scope(begin: Int) -> Int {
    crate::runtime::try_scope(begin)
}

/// Called before each call of a user-defined function: fail instead of overflowing the stack.
/// Called by generated code when a user-defined function call would go below
/// `Runtime::stack_limit`; does not return.
// Under cfg(test) `fail!` panics without using `rt`.
#[cfg_attr(test, allow(unused_variables))]
pub(crate) unsafe extern "C" fn stack_overflow(rt: *mut c_void, site: Int) {
    guard_panic(stringify!(stack_overflow), || {
        (*(rt as *mut Runtime)).site = site as u32;
        fail!(rt, "function call nesting too deep")
    })
}

/// Called on entry to every function with `ZAWK_BACKTRACE` set.
pub(crate) unsafe extern "C" fn trace_enter(runtime: *mut c_void, func: Int) {
    let rt = &mut *(runtime as *mut Runtime);
    rt.calls.push(CallFrame {
        func: func as u32,
        site: rt.site,
    });
}

/// Called on return from every function with `ZAWK_BACKTRACE` set.
pub(crate) unsafe extern "C" fn trace_leave(runtime: *mut c_void) {
    let rt = &mut *(runtime as *mut Runtime);
    rt.calls.pop();
}

pub(crate) unsafe extern "C" fn run_cmd(rt: *mut c_void, cmd: *mut U128) -> Int {
    guard_panic(stringify!(run_cmd), || {
        let rt = rt as *mut Runtime;
        // As in gawk, flush all output first so that it appears before the command's output.
        try_silent_abort!(rt, (*rt).core.write_files.flush_all());
        let cmd: &Str = &*(cmd as *mut Str);
        cmd.with_bytes(runtime::run_command)
    })
}

pub(crate) unsafe extern "C" fn run_cmd2(rt: *mut c_void, cmd: *mut U128) -> *mut c_void {
    guard_panic(stringify!(run_cmd2), || {
        let rt = rt as *mut Runtime;
        // Flush like `system()` so the command sees what the script has written so far.
        try_silent_abort!(rt, (*rt).core.write_files.flush_all());
        let s: &Str = &*(cmd as *mut Str);
        let res = s.with_bytes(runtime::run_command2);
        mem::transmute::<StrMap<Str>, *mut c_void>(res)
    })
}

pub(crate) unsafe extern "C" fn rand_float(runtime: *mut c_void) -> f64 {
    guard_panic(stringify!(rand_float), || {
        let runtime = &mut *(runtime as *mut Runtime);
        runtime.core.rng.random_range(0.0..1.0)
    })
}

pub(crate) unsafe extern "C" fn seed_rng(runtime: *mut c_void, seed: Int) -> Int {
    guard_panic(stringify!(seed_rng), || {
        let runtime = &mut *(runtime as *mut Runtime);
        runtime.core.reseed(seed as u64) as Int
    })
}

pub(crate) unsafe extern "C" fn reseed_rng(runtime: *mut c_void) -> Int {
    guard_panic(stringify!(reseed_rng), || {
        let runtime = &mut *(runtime as *mut Runtime);
        runtime.core.reseed_random() as Int
    })
}

pub(crate) unsafe extern "C" fn read_err(
    runtime: *mut c_void,
    file: *mut c_void,
    is_file: Int,
) -> Int {
    guard_panic(stringify!(read_err), || {
        let runtime = &mut *(runtime as *mut Runtime);
        try_abort!(
            runtime,
            with_input!(&mut runtime.input_data, |(_, read_files)| {
                let file = &*(file as *mut Str);
                if is_file == 0 {
                    read_files.read_err_cmd(file)
                } else {
                    read_files.read_err(file)
                }
            }),
            "unexpected error when reading error status of file:"
        )
    })
}

pub(crate) unsafe extern "C" fn read_err_stdin(runtime: *mut c_void) -> Int {
    guard_panic(stringify!(read_err_stdin), || {
        let runtime = &mut *(runtime as *mut Runtime);
        with_input!(&mut runtime.input_data, |(_, read_files)| read_files
            .read_err_stdin())
    })
}

pub(crate) unsafe extern "C" fn next_line_stdin_fused(runtime: *mut c_void) {
    guard_panic(stringify!(next_line_stdin_fused), || {
        let runtime = &mut *(runtime as *mut Runtime);
        let changed = try_abort_input!(
            runtime,
            with_input!(&mut runtime.input_data, |(line, read_files)| {
                runtime.core.regexes.get_line_stdin_reuse(
                    &runtime.core.vars.rs,
                    &runtime.core.vars.filename,
                    read_files,
                    line,
                )
            }),
            "unexpected error when reading line from stdin:"
        );
        if changed {
            runtime.reset_file_vars();
        }
        let fi = &runtime.core.vars.fi;
        with_input!(&mut runtime.input_data, |(_, read_files)| {
            read_files.sync_named_columns(fi);
        });
    })
}

pub(crate) unsafe extern "C" fn next_file(runtime: *mut c_void) {
    guard_panic(stringify!(next_file), || {
        let runtime = &mut *(runtime as *mut Runtime);
        try_abort!(
            runtime,
            with_input!(&mut runtime.input_data, |(_, read_files)| {
                read_files.next_file()
            })
        );
    })
}

pub(crate) unsafe extern "C" fn next_line_stdin(runtime: *mut c_void) -> U128 {
    guard_panic(stringify!(next_line_stdin), || {
        let runtime = &mut *(runtime as *mut Runtime);
        let (changed, res) = try_abort_input!(
            runtime,
            with_input!(&mut runtime.input_data, |(_, read_files)| {
                runtime.core.regexes.get_line_stdin(
                    &runtime.core.vars.rs,
                    &runtime.core.vars.filename,
                    read_files,
                )
            }),
            "unexpected error when reading line from stdin:"
        );
        if changed {
            runtime.reset_file_vars();
        }
        let fi = &runtime.core.vars.fi;
        with_input!(&mut runtime.input_data, |(_, read_files)| {
            read_files.sync_named_columns(fi);
        });
        mem::transmute::<Str, U128>(res)
    })
}

pub(crate) unsafe extern "C" fn next_line(
    runtime: *mut c_void,
    file: *mut c_void,
    is_file: Int,
) -> U128 {
    guard_panic(stringify!(next_line), || {
        let runtime = &mut *(runtime as *mut Runtime);
        let file = &*(file as *mut Str);
        let res = with_input!(&mut runtime.input_data, |(_, read_files)| {
            runtime
                .core
                .regexes
                .get_line(file, &runtime.core.vars.rs, read_files, is_file != 0)
        });
        match res {
            Ok(res) => mem::transmute::<Str, U128>(res),
            Err(_) => mem::transmute::<Str, U128>("".into()),
        }
    })
}

pub(crate) unsafe extern "C" fn update_used_fields(runtime: *mut c_void) {
    guard_panic(stringify!(update_used_fields), || {
        let runtime = &mut *(runtime as *mut Runtime);
        let fi = &runtime.core.vars.fi;
        with_input!(&mut runtime.input_data, |(_, read_files)| {
            read_files.update_named_columns(fi);
        });
    })
}

pub(crate) unsafe extern "C" fn set_fi_entry(runtime: *mut c_void, key: Int, val: Int) {
    guard_panic(stringify!(set_fi_entry), || {
        let k = mem::transmute::<U128, Str>(get_col(runtime, key));
        let rt = &mut *(runtime as *mut Runtime);
        rt.core.vars.set_fi(k, val);
    })
}

pub(crate) unsafe extern "C" fn split_str(
    runtime: *mut c_void,
    to_split: *mut c_void,
    into_arr: *mut c_void,
    pat: *mut c_void,
) -> Int {
    guard_panic(stringify!(split_str), || {
        let runtime = &mut *(runtime as *mut Runtime);
        let into_arr = mem::transmute::<*mut c_void, StrMap<Str>>(into_arr);
        let to_split = &*(to_split as *mut Str);
        // split(s, a) passes FS explicitly; an empty separator splits into characters.
        let pat = &*(pat as *mut Str);
        if let Err(e) = runtime
            .core
            .regexes
            .split_regex_strmap(pat, to_split, &into_arr)
        {
            fail!(runtime, "{}", e);
        }
        let res = into_arr.len() as Int;
        mem::forget((into_arr, to_split, pat));
        res
    })
}

pub(crate) unsafe extern "C" fn match_arr_str(
    runtime: *mut c_void,
    s: *mut c_void,
    pat: *mut c_void,
    arr: *mut c_void,
    subsep: *mut c_void,
) -> Int {
    guard_panic(stringify!(match_arr_str), || {
        let runtime = &mut *(runtime as *mut Runtime);
        let arr = mem::transmute::<*mut c_void, StrMap<Str>>(arr);
        let s = &*(s as *mut Str);
        let pat = &*(pat as *mut Str);
        let subsep = &*(subsep as *mut Str);
        let core = &mut runtime.core;
        let res = match core
            .regexes
            .regex_match_strmap(&mut core.vars, pat, s, &arr, subsep)
        {
            Ok(res) => res,
            Err(e) => fail!(runtime, "{}", e),
        };
        mem::forget(arr);
        res
    })
}

pub(crate) unsafe extern "C" fn split_int(
    runtime: *mut c_void,
    to_split: *mut c_void,
    into_arr: *mut c_void,
    pat: *mut c_void,
) -> Int {
    guard_panic(stringify!(split_int), || {
        let runtime = &mut *(runtime as *mut Runtime);
        let into_arr = mem::transmute::<*mut c_void, IntMap<Str>>(into_arr);
        let to_split = &*(to_split as *mut Str);
        // split(s, a) passes FS explicitly; an empty separator splits into characters.
        let pat = &*(pat as *mut Str);
        if let Err(e) = runtime
            .core
            .regexes
            .split_regex_intmap(pat, to_split, &into_arr)
        {
            fail!(runtime, "{}", e);
        }
        let res = into_arr.len() as Int;
        mem::forget((into_arr, to_split, pat));
        res
    })
}

// split(s, a, re) with a constant-folded regex.
pub(crate) unsafe extern "C" fn split_int_const(
    to_split: *mut c_void,
    into_arr: *mut c_void,
    pat: *mut c_void,
) -> Int {
    guard_panic(stringify!(split_int_const), || {
        let into_arr = mem::transmute::<*mut c_void, IntMap<Str>>(into_arr);
        let to_split = &*(to_split as *mut Str);
        let pat = &*(pat as *const AwkRegex);
        RegexCache::split_const_intmap(pat, to_split, &into_arr);
        let res = into_arr.len() as Int;
        mem::forget(into_arr);
        res
    })
}

pub(crate) unsafe extern "C" fn split_str_const(
    to_split: *mut c_void,
    into_arr: *mut c_void,
    pat: *mut c_void,
) -> Int {
    guard_panic(stringify!(split_str_const), || {
        let into_arr = mem::transmute::<*mut c_void, StrMap<Str>>(into_arr);
        let to_split = &*(to_split as *mut Str);
        let pat = &*(pat as *const AwkRegex);
        RegexCache::split_const_strmap(pat, to_split, &into_arr);
        let res = into_arr.len() as Int;
        mem::forget(into_arr);
        res
    })
}

pub(crate) unsafe extern "C" fn get_col(runtime: *mut c_void, col: Int) -> U128 {
    guard_panic(stringify!(get_col), || {
        let runtime = &mut *(runtime as *mut Runtime);
        let col_str = with_input!(&mut runtime.input_data, |(line, _)| {
            line.get_col(
                col,
                &runtime.core.vars.split_fs,
                &runtime.core.vars.ofs,
                &mut runtime.core.regexes,
            )
        });
        let res = match col_str {
            Ok(s) => s,
            Err(e) => fail!(runtime, "{}", e),
        };
        mem::transmute::<Str, U128>(res)
    })
}

pub(crate) unsafe extern "C" fn join_csv(runtime: *mut c_void, start: Int, end: Int) -> U128 {
    guard_panic(stringify!(join_csv), || {
        let sep: Str<'static> = ",".into();
        let runtime = &mut *(runtime as *mut Runtime);
        let res = try_abort!(
            runtime,
            with_input!(&mut runtime.input_data, |(line, _)| {
                let nf = try_abort!(
                    runtime,
                    line.nf(&runtime.core.vars.split_fs, &mut runtime.core.regexes),
                    "nf:"
                );
                line.join_cols(start, end, &sep, nf, |s| runtime::escape_csv(&s))
            }),
            "join_csv:"
        );
        mem::transmute::<Str, U128>(res)
    })
}

pub(crate) unsafe extern "C" fn record_csv(runtime: *mut c_void) -> U128 {
    guard_panic(stringify!(record_csv), || {
        line_record(runtime, ",", |s| runtime::escape_csv(&s))
    })
}

pub(crate) unsafe extern "C" fn record_tsv(runtime: *mut c_void) -> U128 {
    guard_panic(stringify!(record_tsv), || {
        line_record(runtime, "\t", |s| runtime::escape_tsv(&s))
    })
}

unsafe fn line_record(
    runtime: *mut c_void,
    sep: &'static str,
    trans: fn(Str<'static>) -> Str<'static>,
) -> U128 {
    let sep: Str<'static> = sep.into();
    let runtime = &mut *(runtime as *mut Runtime);
    let res = try_abort!(
        runtime,
        with_input!(&mut runtime.input_data, |(line, _)| {
            line.record(
                &sep,
                &runtime.core.vars.split_fs,
                &runtime.core.vars.ofs,
                &mut runtime.core.regexes,
                trans,
            )
        }),
        "record:"
    );
    mem::transmute::<Str, U128>(res)
}

pub(crate) unsafe extern "C" fn uuid(version: *mut U128) -> U128 {
    guard_panic(stringify!(uuid), || {
        let version = &*(version as *mut Str);
        let res = Str::from(math_util::uuid(&version.as_str()));
        mem::transmute::<Str, U128>(res)
    })
}

pub(crate) unsafe extern "C" fn snowflake(machine_id: Int) -> Int {
    guard_panic(stringify!(snowflake), || math_util::snowflake(machine_id))
}

pub(crate) unsafe extern "C" fn local_ip() -> U128 {
    guard_panic(stringify!(local_ip), || {
        let local_ip = network::local_ip();
        mem::transmute::<Str, U128>(Str::from(local_ip))
    })
}

pub(crate) unsafe extern "C" fn whoami() -> U128 {
    guard_panic(stringify!(whoami), || {
        mem::transmute::<Str, U128>(Str::from(whoami::username().unwrap_or("".to_owned())))
    })
}

pub(crate) unsafe extern "C" fn version() -> U128 {
    guard_panic(stringify!(version), || {
        mem::transmute::<Str, U128>(Str::from(crate::builtins::VERSION))
    })
}

pub(crate) unsafe extern "C" fn os() -> U128 {
    guard_panic(stringify!(os), || {
        mem::transmute::<Str, U128>(Str::from(os_util::os()))
    })
}

pub(crate) unsafe extern "C" fn os_family() -> U128 {
    guard_panic(stringify!(os_family), || {
        mem::transmute::<Str, U128>(Str::from(os_util::os_family()))
    })
}

pub(crate) unsafe extern "C" fn arch() -> U128 {
    guard_panic(stringify!(arch), || {
        mem::transmute::<Str, U128>(Str::from(os_util::arch()))
    })
}

pub(crate) unsafe extern "C" fn pwd() -> U128 {
    guard_panic(stringify!(pwd), || {
        mem::transmute::<Str, U128>(Str::from(os_util::pwd()))
    })
}

pub(crate) unsafe extern "C" fn user_home() -> U128 {
    guard_panic(stringify!(user_home), || {
        mem::transmute::<Str, U128>(Str::from(os_util::user_home()))
    })
}

pub(crate) unsafe extern "C" fn getenv(name: *mut U128, default_value: *mut U128) -> U128 {
    guard_panic(stringify!(getenv), || {
        let name = &*(name as *mut Str);
        let default_value = &*(default_value as *mut Str);
        let value = os_util::getenv(&name.as_str(), &default_value.as_str());
        let res = Str::from(value);
        mem::transmute::<Str, U128>(res)
    })
}

pub(crate) unsafe extern "C" fn ulid() -> U128 {
    guard_panic(stringify!(ulid), || {
        let ulid = math_util::ulid();
        mem::transmute::<Str, U128>(Str::from(ulid))
    })
}

pub(crate) unsafe extern "C" fn tsid() -> U128 {
    guard_panic(stringify!(tsid), || {
        let tsid = math_util::tsid();
        mem::transmute::<Str, U128>(Str::from(tsid))
    })
}

pub(crate) unsafe extern "C" fn systime_ms() -> Int {
    guard_panic(stringify!(systime_ms), date_time::systime_ms)
}

pub(crate) unsafe extern "C" fn text_func(
    op: Int,
    a: *mut U128,
    b: *mut U128,
    c: *mut U128,
) -> U128 {
    guard_panic(stringify!(text_func), || {
        let op = crate::runtime::text_funcs::TextOp::from_code(op).expect("invalid text op");
        let a = &*(a as *mut Str);
        let b = &*(b as *mut Str);
        let c = &*(c as *mut Str);
        let res = crate::runtime::text_funcs::eval_str(op, a, b, c);
        mem::transmute::<Str, U128>(res)
    })
}

pub(crate) unsafe extern "C" fn ord(s: *mut U128) -> Int {
    guard_panic(stringify!(ord), || {
        let s = &*(s as *mut Str);
        s.with_bytes(crate::runtime::text_funcs::ord)
    })
}

pub(crate) unsafe extern "C" fn bar(x: Float, min: Float, max: Float, width: Float) -> U128 {
    guard_panic(stringify!(bar), || {
        let res = Str::from(crate::runtime::text_funcs::bar(x, min, max, width));
        mem::transmute::<Str, U128>(res)
    })
}

pub(crate) unsafe extern "C" fn systime() -> Int {
    guard_panic(stringify!(systime), || {
        let seconds = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        seconds as Int
    })
}

pub(crate) unsafe extern "C" fn encode(format: *mut U128, text: *mut U128) -> U128 {
    guard_panic(stringify!(encode), || {
        let format = &*(format as *mut Str);
        let text = &*(text as *mut Str);
        let bytes = text.with_bytes(|bs| encoding::encode_bytes(&format.as_str(), bs));
        let res = Str::from_bytes(&bytes);
        mem::transmute::<Str, U128>(res)
    })
}

pub(crate) unsafe extern "C" fn decode(format: *mut U128, text: *mut U128) -> U128 {
    guard_panic(stringify!(decode), || {
        let format = &*(format as *mut Str);
        let text = &*(text as *mut Str);
        let date_time_text = text.with_bytes(|bs| encoding::decode(&format.as_str(), bs));
        let res = Str::from_bytes(&date_time_text);
        mem::transmute::<Str, U128>(res)
    })
}

pub(crate) unsafe extern "C" fn escape(format: *mut U128, text: *mut U128) -> U128 {
    guard_panic(stringify!(escape), || {
        let format = &*(format as *mut Str);
        let text = &*(text as *mut Str);
        let res = text.escape(format);
        mem::transmute::<Str, U128>(res)
    })
}

pub(crate) unsafe extern "C" fn color(spec: *mut U128, text: *mut U128) -> U128 {
    guard_panic(stringify!(color), || {
        let spec = &*(spec as *mut Str);
        let text = &*(text as *mut Str);
        let res = text.color(spec);
        mem::transmute::<Str, U128>(res)
    })
}

pub(crate) unsafe extern "C" fn digest(algorithm: *mut U128, text: *mut U128) -> U128 {
    guard_panic(stringify!(digest), || {
        let algorithm = &*(algorithm as *mut Str);
        let text = &*(text as *mut Str);
        let date_time_text =
            text.with_bytes(|bs| runtime::crypto::digest(&algorithm.as_str(), bs));
        let res = Str::from(date_time_text);
        mem::transmute::<Str, U128>(res)
    })
}

pub(crate) unsafe extern "C" fn hmac(
    algorithm: *mut U128,
    key: *mut U128,
    text: *mut U128,
) -> U128 {
    guard_panic(stringify!(hmac), || {
        let algorithm = &*(algorithm as *mut Str);
        let key = &*(key as *mut Str);
        let text = &*(text as *mut Str);
        let date_time_text = key.with_bytes(|key| {
            text.with_bytes(|bs| runtime::crypto::hmac(&algorithm.as_str(), key, bs))
        });
        let res = Str::from(date_time_text);
        mem::transmute::<Str, U128>(res)
    })
}

pub(crate) unsafe extern "C" fn jwt(
    algorithm: *mut U128,
    key: *mut U128,
    payload: *mut c_void,
) -> U128 {
    guard_panic(stringify!(jwt), || {
        let algorithm = &*(algorithm as *mut Str);
        let key = &*(key as *mut Str);
        let payload = mem::transmute::<*mut c_void, StrMap<Str>>(payload);
        let date_time_text = runtime::crypto::jwt(&algorithm.as_str(), &key.as_str(), &payload);
        mem::forget(payload);
        let res = Str::from(date_time_text);
        mem::transmute::<Str, U128>(res)
    })
}

pub(crate) unsafe extern "C" fn dejwt(key: *mut U128, token: *mut U128) -> *mut c_void {
    guard_panic(stringify!(dejwt), || {
        let key = &*(key as *mut Str);
        let token = &*(token as *mut Str);
        let jwt = runtime::crypto::dejwt(&key.as_str(), &token.as_str());
        mem::transmute::<StrMap<Str>, *mut c_void>(jwt)
    })
}

pub(crate) unsafe extern "C" fn encrypt(
    mode: *mut U128,
    plain_text: *mut U128,
    key: *mut U128,
) -> U128 {
    guard_panic(stringify!(encrypt), || {
        let mode = &*(mode as *mut Str);
        let plain_text = &*(plain_text as *mut Str);
        let key = &*(key as *mut Str);
        let encrypted_text = plain_text
            .with_bytes(|bs| runtime::crypto::encrypt(&mode.as_str(), bs, &key.as_str()));
        let res = Str::from(encrypted_text);
        mem::transmute::<Str, U128>(res)
    })
}

pub(crate) unsafe extern "C" fn decrypt(
    mode: *mut U128,
    encrypted_text: *mut U128,
    key: *mut U128,
) -> U128 {
    guard_panic(stringify!(decrypt), || {
        let mode = &*(mode as *mut Str);
        let encrypted_text = &*(encrypted_text as *mut Str);
        let key = &*(key as *mut Str);
        let plain_text =
            runtime::crypto::decrypt(&mode.as_str(), &encrypted_text.as_str(), &key.as_str());
        let res = Str::from_bytes(&plain_text);
        mem::transmute::<Str, U128>(res)
    })
}

pub(crate) unsafe extern "C" fn strftime(
    rt: *mut c_void,
    format: *mut U128,
    timestamp: Int,
    flags: Int,
    timezone: *mut U128,
) -> U128 {
    guard_panic(stringify!(strftime), || {
        let rt = &mut *(rt as *mut Runtime);
        let format = &*(format as *mut Str);
        let timezone = &*(timezone as *mut Str);
        let text =
            date_time::awk_strftime(&rt.core.vars.procinfo, format, timestamp, flags, timezone);
        mem::transmute::<Str, U128>(Str::from(text))
    })
}

pub(crate) unsafe extern "C" fn trim(src: *mut U128, pat: *mut U128) -> U128 {
    guard_panic(stringify!(trim), || {
        let src = &*(src as *mut Str);
        let pat = &*(pat as *mut Str);
        let res = src.trim(pat);
        mem::transmute::<Str, U128>(res)
    })
}

pub(crate) unsafe extern "C" fn strtonum(text: *mut U128) -> Float {
    guard_panic(stringify!(strtonum), || {
        let text = &*(text as *mut Str);
        text.with_bytes(runtime::str_to_num)
    })
}

pub(crate) unsafe extern "C" fn not_strnum(text: *mut U128) -> Int {
    guard_panic(stringify!(not_strnum), || {
        let text = &*(text as *mut Str);
        text.with_bytes(|bs| crate::runtime::compare::str_is_false(bs, true)) as Int
    })
}

pub(crate) unsafe extern "C" fn awk_strtonum(text: *mut U128, strnum: Int) -> Float {
    guard_panic(stringify!(awk_strtonum), || {
        let text = &*(text as *mut Str);
        text.with_bytes(|bs| math_util::awk_strtonum(bs, strnum != 0))
    })
}

pub(crate) unsafe extern "C" fn capitalize(text: *mut U128) -> U128 {
    guard_panic(stringify!(capitalize), || {
        let text = &*(text as *mut Str);
        let res = text.capitalize();
        mem::transmute::<Str, U128>(res)
    })
}

pub(crate) unsafe extern "C" fn format_bytes(size: Float) -> U128 {
    guard_panic(stringify!(format_bytes), || {
        let res = math_util::format_bytes(size);
        mem::transmute::<Str, U128>(Str::from(res))
    })
}

pub(crate) unsafe extern "C" fn to_bytes(text: *mut U128) -> Int {
    guard_panic(stringify!(to_bytes), || {
        let text = &*(text as *mut Str);
        math_util::to_bytes(&text.as_str())
    })
}

pub(crate) unsafe extern "C" fn starts_with(text: *mut U128, prefix: *mut U128) -> Int {
    guard_panic(stringify!(starts_with), || {
        let text = &*(text as *mut Str);
        let prefix = &*(prefix as *mut Str);
        if text.has_prefix(prefix) { 1 } else { 0 }
    })
}

pub(crate) unsafe extern "C" fn ends_with(text: *mut U128, suffix: *mut U128) -> Int {
    guard_panic(stringify!(ends_with), || {
        let text = &*(text as *mut Str);
        let suffix = &*(suffix as *mut Str);
        if text.has_suffix(suffix) { 1 } else { 0 }
    })
}

pub(crate) unsafe extern "C" fn text_contains(text: *mut U128, child: *mut U128) -> Int {
    guard_panic(stringify!(text_contains), || {
        let text = &*(text as *mut Str);
        let child = &*(child as *mut Str);
        if text.has_substr(child) { 1 } else { 0 }
    })
}

pub(crate) unsafe extern "C" fn eq_ignore_case(left: *mut U128, right: *mut U128) -> Int {
    guard_panic(stringify!(eq_ignore_case), || {
        let left = &*(left as *mut Str);
        let right = &*(right as *mut Str);
        if left.eq_ignore_case(right) { 1 } else { 0 }
    })
}

pub(crate) unsafe extern "C" fn uncapitalize(text: *mut U128) -> U128 {
    guard_panic(stringify!(uncapitalize), || {
        let text = &*(text as *mut Str);
        let res = text.uncapitalize();
        mem::transmute::<Str, U128>(res)
    })
}

pub(crate) unsafe extern "C" fn camel_case(text: *mut U128) -> U128 {
    guard_panic(stringify!(camel_case), || {
        let text = &*(text as *mut Str);
        let res = text.camel_case();
        mem::transmute::<Str, U128>(res)
    })
}

pub(crate) unsafe extern "C" fn kebab_case(text: *mut U128) -> U128 {
    guard_panic(stringify!(kebab_case), || {
        let text = &*(text as *mut Str);
        let res = text.kebab_case();
        mem::transmute::<Str, U128>(res)
    })
}

pub(crate) unsafe extern "C" fn snake_case(text: *mut U128) -> U128 {
    guard_panic(stringify!(snake_case), || {
        let text = &*(text as *mut Str);
        let res = text.snake_case();
        mem::transmute::<Str, U128>(res)
    })
}

pub(crate) unsafe extern "C" fn title_case(text: *mut U128) -> U128 {
    guard_panic(stringify!(title_case), || {
        let text = &*(text as *mut Str);
        let res = text.title_case();
        mem::transmute::<Str, U128>(res)
    })
}

pub(crate) unsafe extern "C" fn pascal_case(text: *mut U128) -> U128 {
    guard_panic(stringify!(pascal_case), || {
        let text = &*(text as *mut Str);
        let res = text.pascal_case();
        mem::transmute::<Str, U128>(res)
    })
}

pub(crate) unsafe extern "C" fn figlet(text: *mut U128) -> U128 {
    guard_panic(stringify!(figlet), || {
        let text = &*(text as *mut Str);
        let res = string_util::figlet(&text.as_str());
        mem::transmute::<Str, U128>(Str::from(res))
    })
}

pub(crate) unsafe extern "C" fn pad_left(text: *mut U128, len: Int, pad: *mut U128) -> U128 {
    guard_panic(stringify!(pad_left), || {
        let text = &*(text as *mut Str);
        let pad = &*(pad as *mut Str);
        let res = or_fail(string_util::pad_left(
            &text.as_text(),
            len,
            &pad.as_text(),
        ));
        mem::transmute::<Str, U128>(Str::from_text(res))
    })
}

pub(crate) unsafe extern "C" fn pad_right(text: *mut U128, len: Int, pad: *mut U128) -> U128 {
    guard_panic(stringify!(pad_right), || {
        let text = &*(text as *mut Str);
        let pad = &*(pad as *mut Str);
        let res = or_fail(string_util::pad_right(
            &text.as_text(),
            len,
            &pad.as_text(),
        ));
        mem::transmute::<Str, U128>(Str::from_text(res))
    })
}

pub(crate) unsafe extern "C" fn pad_both(text: *mut U128, len: Int, pad: *mut U128) -> U128 {
    guard_panic(stringify!(pad_both), || {
        let text = &*(text as *mut Str);
        let pad = &*(pad as *mut Str);
        let res = or_fail(string_util::pad_both(
            &text.as_text(),
            len,
            &pad.as_text(),
        ));
        mem::transmute::<Str, U128>(Str::from_text(res))
    })
}

pub(crate) unsafe extern "C" fn strcmp(text1: *mut U128, text2: *mut U128) -> Int {
    guard_panic(stringify!(strcmp), || {
        let text1 = &*(text1 as *mut Str);
        let text2 = &*(text2 as *mut Str);
        text1.with_bytes(|a| text2.with_bytes(|b| string_util::strcmp(a, b)))
    })
}

pub(crate) unsafe extern "C" fn similar(text1: *mut U128, text2: *mut U128) -> Float {
    guard_panic(stringify!(similar), || {
        let text1 = &*(text1 as *mut Str);
        let text2 = &*(text2 as *mut Str);
        text1.with_bytes(|a| text2.with_bytes(|b| string_util::similar(a, b)))
    })
}

pub(crate) unsafe extern "C" fn mask(text: *mut U128) -> U128 {
    guard_panic(stringify!(mask), || {
        let text = &*(text as *mut Str);
        let res = text.mask();
        mem::transmute::<Str, U128>(res)
    })
}

pub(crate) unsafe extern "C" fn repeat(text: *mut U128, n: Int) -> U128 {
    guard_panic(stringify!(repeat), || {
        let text = &*(text as *mut Str);
        let res = or_fail(text.repeat(n));
        mem::transmute::<Str, U128>(res)
    })
}

pub(crate) unsafe extern "C" fn wrap(text: *mut U128, width: Int) -> U128 {
    guard_panic(stringify!(wrap), || {
        let text = &*(text as *mut Str);
        let res = text.wrap(width);
        mem::transmute::<Str, U128>(res)
    })
}

pub(crate) unsafe extern "C" fn default_if_empty(
    text: *mut U128,
    default_value: *mut U128,
) -> U128 {
    guard_panic(stringify!(default_if_empty), || {
        let text = &*(text as *mut Str);
        let default_value = &*(default_value as *mut Str);
        let res = text.default_if_empty(default_value);
        mem::transmute::<Str, U128>(res)
    })
}

pub(crate) unsafe extern "C" fn append_if_missing(text: *mut U128, suffix: *mut U128) -> U128 {
    guard_panic(stringify!(append_if_missing), || {
        let text = &*(text as *mut Str);
        let suffix = &*(suffix as *mut Str);
        let res = text.append_if_missing(suffix);
        mem::transmute::<Str, U128>(res)
    })
}

pub(crate) unsafe extern "C" fn prepend_if_missing(text: *mut U128, prefix: *mut U128) -> U128 {
    guard_panic(stringify!(prepend_if_missing), || {
        let text = &*(text as *mut Str);
        let prefix = &*(prefix as *mut Str);
        let res = text.prepend_if_missing(prefix);
        mem::transmute::<Str, U128>(res)
    })
}

pub(crate) unsafe extern "C" fn remove_if_begin(text: *mut U128, prefix: *mut U128) -> U128 {
    guard_panic(stringify!(remove_if_begin), || {
        let text = &*(text as *mut Str);
        let prefix = &*(prefix as *mut Str);
        let res = text.remove_if_begin(prefix);
        mem::transmute::<Str, U128>(res)
    })
}

pub(crate) unsafe extern "C" fn remove_if_end(text: *mut U128, suffix: *mut U128) -> U128 {
    guard_panic(stringify!(remove_if_end), || {
        let text = &*(text as *mut Str);
        let suffix = &*(suffix as *mut Str);
        let res = text.remove_if_end(suffix);
        mem::transmute::<Str, U128>(res)
    })
}

pub(crate) unsafe extern "C" fn quote(text: *mut U128) -> U128 {
    guard_panic(stringify!(quote), || {
        let text = &*(text as *mut Str);
        let res = text.quote();
        mem::transmute::<Str, U128>(res)
    })
}

pub(crate) unsafe extern "C" fn double_quote(text: *mut U128) -> U128 {
    guard_panic(stringify!(double_quote), || {
        let text = &*(text as *mut Str);
        let res = text.double_quote();
        mem::transmute::<Str, U128>(res)
    })
}

pub(crate) unsafe extern "C" fn words(text: *mut U128) -> *mut c_void {
    guard_panic(stringify!(words), || {
        let text = &*(text as *mut Str);
        let res = text.words();
        mem::transmute::<IntMap<Str>, *mut c_void>(res)
    })
}

pub(crate) unsafe extern "C" fn lines(text: *mut U128) -> *mut c_void {
    guard_panic(stringify!(lines), || {
        let text = &*(text as *mut Str);
        let res = text.lines();
        mem::transmute::<IntMap<Str>, *mut c_void>(res)
    })
}

pub(crate) unsafe extern "C" fn truncate(
    src: *mut U128,
    len: Int,
    place_holder: *mut U128,
) -> U128 {
    guard_panic(stringify!(truncate), || {
        let src = &*(src as *mut Str);
        let place_holder = &*(place_holder as *mut Str);
        let res = src.truncate(len, place_holder);
        mem::transmute::<Str, U128>(res)
    })
}

pub(crate) unsafe extern "C" fn parse(text: *mut U128, template: *mut U128) -> *mut c_void {
    guard_panic(stringify!(parse), || {
        let text = &*(text as *mut Str);
        let template = &*(template as *mut Str);
        let res = string_util::parse(&text.as_text(), &template.as_text()).unescape_text();
        mem::transmute::<StrMap<Str>, *mut c_void>(res)
    })
}

pub(crate) unsafe extern "C" fn rparse(text: *mut U128, template: *mut U128) -> *mut c_void {
    guard_panic(stringify!(rparse), || {
        let text = &*(text as *mut Str);
        let template = &*(template as *mut Str);
        let res = string_util::rparse(&text.as_text(), &template.as_text()).unescape_text();
        mem::transmute::<IntMap<Str>, *mut c_void>(res)
    })
}

pub(crate) unsafe extern "C" fn kv_get(namespace: *mut U128, key: *mut U128) -> U128 {
    guard_panic(stringify!(kv_get), || {
        let namespace = &*(namespace as *mut Str);
        let key = &*(key as *mut Str);
        let value = kv::kv_get(&namespace.as_str(), &key.as_str());
        mem::transmute::<Str, U128>(Str::from(value))
    })
}

pub(crate) unsafe extern "C" fn kv_put(namespace: *mut U128, key: *mut U128, value: *mut U128) {
    guard_panic(stringify!(kv_put), || {
        let namespace = &*(namespace as *mut Str);
        let key = &*(key as *mut Str);
        let value = &*(value as *mut Str);
        kv::kv_put(&namespace.as_str(), &key.as_str(), &value.as_str());
    })
}

pub(crate) unsafe extern "C" fn kv_delete(namespace: *mut U128, key: *mut U128) {
    guard_panic(stringify!(kv_delete), || {
        let namespace = &*(namespace as *mut Str);
        let key = &*(key as *mut Str);
        kv::kv_delete(&namespace.as_str(), &key.as_str());
    })
}

pub(crate) unsafe extern "C" fn kv_clear(namespace: *mut U128) {
    guard_panic(stringify!(kv_clear), || {
        let namespace = &*(namespace as *mut Str);
        kv::kv_clear(&namespace.as_str());
    })
}

pub(crate) unsafe extern "C" fn read_all(path: *mut U128) -> U128 {
    guard_panic(stringify!(read_all), || {
        let path = &*(path as *mut Str);
        let value = string_util::read_all(&path.as_str());
        mem::transmute::<Str, U128>(Str::from(value))
    })
}

pub(crate) unsafe extern "C" fn write_all(path: *mut U128, content: *mut U128) {
    guard_panic(stringify!(write_all), || {
        let path = &*(path as *mut Str);
        let content = &*(content as *mut Str);
        string_util::write_all(&path.as_str(), &content.as_str());
    })
}

pub(crate) unsafe extern "C" fn read_config(path: *mut U128) -> *mut c_void {
    guard_panic(stringify!(read_config), || {
        let path = &*(path as *mut Str);
        let res = config_util::read_config(&path.as_str());
        mem::transmute::<StrMap<Str>, *mut c_void>(res)
    })
}

pub(crate) unsafe extern "C" fn log_debug(runtime: *mut c_void, message: *mut U128) {
    guard_panic(stringify!(log_debug), || {
        let runtime = &mut *(runtime as *mut Runtime);
        let file_name = &runtime.core.vars.filename;
        let message = &*(message as *mut Str);
        logging::log_debug(&file_name.as_str(), &message.as_str());
    })
}

pub(crate) unsafe extern "C" fn log_info(runtime: *mut c_void, message: *mut U128) {
    guard_panic(stringify!(log_info), || {
        let runtime = &mut *(runtime as *mut Runtime);
        let file_name = &runtime.core.vars.filename;
        let message = &*(message as *mut Str);
        logging::log_info(&file_name.as_str(), &message.as_str());
    })
}

pub(crate) unsafe extern "C" fn log_warn(runtime: *mut c_void, message: *mut U128) {
    guard_panic(stringify!(log_warn), || {
        let runtime = &mut *(runtime as *mut Runtime);
        let file_name = &runtime.core.vars.filename;
        let message = &*(message as *mut Str);
        logging::log_warn(&file_name.as_str(), &message.as_str());
    })
}

pub(crate) unsafe extern "C" fn log_error(runtime: *mut c_void, message: *mut U128) {
    guard_panic(stringify!(log_error), || {
        let runtime = &mut *(runtime as *mut Runtime);
        let file_name = &runtime.core.vars.filename;
        let message = &*(message as *mut Str);
        logging::log_error(&file_name.as_str(), &message.as_str());
    })
}

pub(crate) unsafe extern "C" fn publish(namespace: *mut U128, body: *mut U128) {
    guard_panic(stringify!(publish), || {
        let namespace = &*(namespace as *mut Str);
        let body = &*(body as *mut Str);
        network::publish(&namespace.as_str(), &body.as_str());
    })
}

pub(crate) unsafe extern "C" fn bf_insert(item: *mut U128, group: *mut U128) {
    guard_panic(stringify!(bf_insert), || {
        let item = &*(item as *mut Str);
        let group = &*(group as *mut Str);
        item.with_bytes(|item| encoding::bf_insert(item, &group.as_str()));
    })
}

pub(crate) unsafe extern "C" fn bf_contains(item: *mut U128, group: *mut U128) -> Int {
    guard_panic(stringify!(bf_contains), || {
        let item = &*(item as *mut Str);
        let group = &*(group as *mut Str);
        item.with_bytes(|item| encoding::bf_contains(item, &group.as_str()))
    })
}

pub(crate) unsafe extern "C" fn bf_icontains(item: *mut U128, group: *mut U128) -> Int {
    guard_panic(stringify!(bf_icontains), || {
        let item = &*(item as *mut Str);
        let group = &*(group as *mut Str);
        item.with_bytes(|item| encoding::bf_icontains(item, &group.as_str()))
    })
}

pub(crate) unsafe extern "C" fn jev(
    record: *mut U128,
    instructions: *mut U128,
    threshold: Float,
) -> Int {
    guard_panic(stringify!(jev), || {
        let record = &*(record as *mut Str);
        let instructions = &*(instructions as *mut Str);
        jev_functions::jev(&record.as_str(), &instructions.as_str(), threshold)
    })
}

pub(crate) unsafe extern "C" fn jev_prob(record: *mut U128, instructions: *mut U128) -> Float {
    guard_panic(stringify!(jev_prob), || {
        let record = &*(record as *mut Str);
        let instructions = &*(instructions as *mut Str);
        jev_functions::jev_prob(&record.as_str(), &instructions.as_str())
    })
}

pub(crate) unsafe extern "C" fn jev_choice(
    record: *mut U128,
    instructions: *mut U128,
    options: *mut U128,
) -> U128 {
    guard_panic(stringify!(jev_choice), || {
        let record = &*(record as *mut Str);
        let instructions = &*(instructions as *mut Str);
        let options = &*(options as *mut Str);
        let result = jev_functions::jev_choice(
            &record.as_str(),
            &instructions.as_str(),
            &options.as_str(),
        );
        mem::transmute::<Str, U128>(Str::from(result))
    })
}

pub(crate) unsafe extern "C" fn jev_score(
    record: *mut U128,
    instructions: *mut U128,
    levels: *mut U128,
) -> Float {
    guard_panic(stringify!(jev_score), || {
        let record = &*(record as *mut Str);
        let instructions = &*(instructions as *mut Str);
        let levels = &*(levels as *mut Str);
        jev_functions::jev_score(
            &record.as_str(),
            &instructions.as_str(),
            &levels.as_str(),
        )
    })
}

pub(crate) unsafe extern "C" fn fake(data: *mut U128, locale: *mut U128) -> U128 {
    guard_panic(stringify!(fake), || {
        let data = &*(data as *mut Str);
        let locale = &*(locale as *mut Str);
        let result = faker::fake(&data.as_str(), &locale.as_str());
        mem::transmute::<Str, U128>(Str::from(result))
    })
}

pub(crate) unsafe extern "C" fn mktime(date_time_text: *mut U128, utc: Int, timezone: Int) -> Int {
    guard_panic(stringify!(mktime), || {
        let dt_text = &*(date_time_text as *mut Str);
        date_time::mktime(&dt_text.as_str(), utc != 0, timezone)
    })
}

pub(crate) unsafe extern "C" fn duration(expr: *mut U128) -> Int {
    guard_panic(stringify!(duration), || {
        let expr = &*(expr as *mut Str);
        date_time::duration(&expr.as_str()) as Int
    })
}

pub(crate) unsafe extern "C" fn strptime(
    text: *mut U128,
    format: *mut U128,
    timezone: *mut U128,
) -> Int {
    guard_panic(stringify!(strptime), || {
        let text = &*(text as *mut Str);
        let format = &*(format as *mut Str);
        let timezone = &*(timezone as *mut Str);
        date_time::strptime(&text.as_str(), &format.as_str(), &timezone.as_str())
    })
}

pub(crate) unsafe extern "C" fn uuid_extract_timestamp(id: *mut U128, epoch_ms: Int) -> Int {
    guard_panic(stringify!(uuid_extract_timestamp), || {
        let id = &*(id as *mut Str);
        math_util::uuid_extract_timestamp(&id.as_str(), epoch_ms)
    })
}

pub(crate) unsafe extern "C" fn date_add(timestamp: Int, n: Int, unit: *mut U128) -> Int {
    guard_panic(stringify!(date_add), || {
        let unit = &*(unit as *mut Str);
        date_time::date_add(timestamp, n, &unit.as_str())
    })
}

pub(crate) unsafe extern "C" fn date_add_str(
    date_time_text: *mut U128,
    n: Int,
    unit: *mut U128,
) -> Int {
    guard_panic(stringify!(date_add_str), || {
        let date_time_text = &*(date_time_text as *mut Str);
        let unit = &*(unit as *mut Str);
        date_time::date_add_str(&date_time_text.as_str(), n, &unit.as_str())
    })
}

pub(crate) unsafe extern "C" fn date_diff(unit: *mut U128, start: Int, end: Int) -> Int {
    guard_panic(stringify!(date_diff), || {
        let unit = &*(unit as *mut Str);
        date_time::date_diff(&unit.as_str(), start, end)
    })
}

pub(crate) unsafe extern "C" fn date_trunc(unit: *mut U128, timestamp: Int) -> Int {
    guard_panic(stringify!(date_trunc), || {
        let unit = &*(unit as *mut Str);
        date_time::date_trunc(&unit.as_str(), timestamp)
    })
}

pub(crate) unsafe extern "C" fn to_iso8601(timestamp: Int) -> U128 {
    guard_panic(stringify!(to_iso8601), || {
        mem::transmute::<Str, U128>(Str::from(date_time::to_iso8601(timestamp)))
    })
}

pub(crate) unsafe extern "C" fn date_diff_str(
    unit: *mut U128,
    start: *mut U128,
    end: *mut U128,
) -> Int {
    guard_panic(stringify!(date_diff_str), || {
        let unit = &*(unit as *mut Str);
        let start = &*(start as *mut Str);
        let end = &*(end as *mut Str);
        date_time::date_diff_str(&unit.as_str(), &start.as_str(), &end.as_str())
    })
}

pub(crate) unsafe extern "C" fn date_trunc_str(unit: *mut U128, date_time_text: *mut U128) -> Int {
    guard_panic(stringify!(date_trunc_str), || {
        let unit = &*(unit as *mut Str);
        let date_time_text = &*(date_time_text as *mut Str);
        date_time::date_trunc_str(&unit.as_str(), &date_time_text.as_str())
    })
}

pub(crate) unsafe extern "C" fn to_iso8601_str(date_time_text: *mut U128) -> U128 {
    guard_panic(stringify!(to_iso8601_str), || {
        let date_time_text = &*(date_time_text as *mut Str);
        let result = date_time::to_iso8601_str(&date_time_text.as_str());
        mem::transmute::<Str, U128>(Str::from(result))
    })
}

/// Applies `pick` (`math_util::min` or `max`) to the `num_args` strings pointed to by `args`.
unsafe fn pick_strs(args: *mut usize, num_args: Int, pick: fn(&[&str]) -> String) -> U128 {
    let items: &[&Str] =
        slice::from_raw_parts(args as *const usize as *const &Str, num_args as usize);
    let strs: smallvec::SmallVec<[_; 8]> = items.iter().map(|s| s.as_str()).collect();
    let strs: smallvec::SmallVec<[&str; 8]> = strs.iter().map(|s| &**s).collect();
    mem::transmute::<Str, U128>(Str::from(pick(&strs)))
}

pub(crate) unsafe extern "C" fn min(args: *mut usize, num_args: Int) -> U128 {
    guard_panic(stringify!(min), || {
        pick_strs(args, num_args, math_util::min)
    })
}

pub(crate) unsafe extern "C" fn max(args: *mut usize, num_args: Int) -> U128 {
    guard_panic(stringify!(max), || {
        pick_strs(args, num_args, math_util::max)
    })
}

/// `row_hash(cols...)`: `args` points to `num_args` strings (see `CodeGenerator::row_hash_n`).
pub(crate) unsafe extern "C" fn row_hash(args: *mut usize, num_args: Int) -> Int {
    guard_panic(stringify!(row_hash), || {
        let cols: &[&Str] =
            slice::from_raw_parts(args as *const usize as *const &Str, num_args as usize);
        runtime::crypto::row_hash(cols)
    })
}

/// `bucket(x, edges...)`: `edges` points to `num_edges` floats (see `CodeGenerator::bucket_n`).
pub(crate) unsafe extern "C" fn bucket(x: Float, edges: *const Float, num_edges: Int) -> Int {
    guard_panic(stringify!(bucket), || {
        let edges = slice::from_raw_parts(edges, num_edges as usize);
        math_util::bucket(x, edges)
    })
}

/// The arguments of a DataFrame function, as passed by `CodeGenerator::df_n`.
unsafe fn df_args<'b, 'a>(args: *mut usize, num_args: Int) -> &'b [&'b Str<'a>] {
    slice::from_raw_parts(args as *const usize as *const &Str, num_args as usize)
}

pub(crate) unsafe extern "C" fn df_call_str(
    runtime: *mut c_void,
    op: Int,
    args: *mut usize,
    num_args: Int,
) -> U128 {
    guard_panic(stringify!(df_call_str), || {
        let rt = &mut *(runtime as *mut Runtime);
        let op = crate::runtime::df::DfOp::from_code(op).expect("invalid dataframe op");
        let items = df_args(args, num_args);
        // An error writing the output ends the program silently, as for print.
        let res = try_silent_abort!(rt, crate::runtime::df::call_str(&mut rt.core, op, items));
        mem::transmute::<Str, U128>(res)
    })
}

pub(crate) unsafe extern "C" fn df_call_int(
    runtime: *mut c_void,
    op: Int,
    args: *mut usize,
    num_args: Int,
) -> Int {
    guard_panic(stringify!(df_call_int), || {
        let rt = &mut *(runtime as *mut Runtime);
        let op = crate::runtime::df::DfOp::from_code(op).expect("invalid dataframe op");
        let items = df_args(args, num_args);
        try_silent_abort!(rt, crate::runtime::df::call_int(&mut rt.core, op, items))
    })
}

pub(crate) unsafe extern "C" fn df_columns(d: *mut U128, arr: *mut c_void) -> Int {
    guard_panic(stringify!(df_columns), || {
        let d = &*(d as *mut Str);
        let arr = mem::transmute::<*mut c_void, IntMap<Str>>(arr);
        let res = crate::runtime::df::columns(d, &arr);
        mem::forget(arr);
        res
    })
}

pub(crate) unsafe extern "C" fn df_col(d: *mut U128, col: *mut U128, arr: *mut c_void) -> Int {
    guard_panic(stringify!(df_col), || {
        let d = &*(d as *mut Str);
        let col = &*(col as *mut Str);
        let arr = mem::transmute::<*mut c_void, IntMap<Str>>(arr);
        let res = crate::runtime::df::col(d, col, &arr);
        mem::forget(arr);
        res
    })
}

pub(crate) unsafe extern "C" fn df_row(d: *mut U128, row: *mut U128, arr: *mut c_void) -> Int {
    guard_panic(stringify!(df_row), || {
        let d = &*(d as *mut Str);
        let row = &*(row as *mut Str);
        let arr = mem::transmute::<*mut c_void, StrMap<Str>>(arr);
        let res = crate::runtime::df::row(d, row, &arr);
        mem::forget(arr);
        res
    })
}

pub(crate) unsafe extern "C" fn df_to_map(
    d: *mut U128,
    key: *mut U128,
    val: *mut U128,
    arr: *mut c_void,
) -> Int {
    guard_panic(stringify!(df_to_map), || {
        let d = &*(d as *mut Str);
        let key = &*(key as *mut Str);
        let val = &*(val as *mut Str);
        let arr = mem::transmute::<*mut c_void, StrMap<Str>>(arr);
        let res = crate::runtime::df::to_map(d, key, val, &arr);
        mem::forget(arr);
        res
    })
}

pub(crate) unsafe extern "C" fn df_from_array(arr: *mut c_void, names: *mut U128) -> U128 {
    guard_panic(stringify!(df_from_array), || {
        let arr = mem::transmute::<*mut c_void, StrMap<Str>>(arr);
        let names = &*(names as *mut Str);
        let res = crate::runtime::df::from_array(&arr, names);
        mem::forget(arr);
        mem::transmute::<Str, U128>(res)
    })
}

pub(crate) unsafe extern "C" fn seq(start: Float, step: Float, end: Float) -> *mut c_void {
    guard_panic(stringify!(seq), || {
        let arr = or_fail(math_util::seq(start, step, end));
        mem::transmute::<IntMap<Float>, *mut c_void>(arr)
    })
}

pub(crate) unsafe extern "C" fn uniq(src: *mut c_void, param: *mut U128) -> *mut c_void {
    guard_panic(stringify!(uniq), || {
        let src = mem::transmute::<*mut c_void, IntMap<Str>>(src);
        let param = &*(param as *mut Str);
        let res = math_util::uniq(&src, &param.as_str());
        mem::forget(src);
        mem::transmute::<IntMap<Str>, *mut c_void>(res)
    })
}

pub(crate) unsafe extern "C" fn uniq_int(src: *mut c_void, param: *mut U128) -> *mut c_void {
    guard_panic(stringify!(uniq_int), || {
        let src = mem::transmute::<*mut c_void, IntMap<Int>>(src);
        let param = &*(param as *mut Str);
        let res = math_util::uniq(&src, &param.as_str());
        mem::forget(src);
        mem::transmute::<IntMap<Int>, *mut c_void>(res)
    })
}

pub(crate) unsafe extern "C" fn uniq_float(src: *mut c_void, param: *mut U128) -> *mut c_void {
    guard_panic(stringify!(uniq_float), || {
        let src = mem::transmute::<*mut c_void, IntMap<Float>>(src);
        let param = &*(param as *mut Str);
        let res = math_util::uniq(&src, &param.as_str());
        mem::forget(src);
        mem::transmute::<IntMap<Float>, *mut c_void>(res)
    })
}

pub(crate) unsafe extern "C" fn join_tsv(runtime: *mut c_void, start: Int, end: Int) -> U128 {
    guard_panic(stringify!(join_tsv), || {
        let sep: Str<'static> = "\t".into();
        let runtime = &mut *(runtime as *mut Runtime);
        let res = try_abort!(
            runtime,
            with_input!(&mut runtime.input_data, |(line, _)| {
                let nf = try_abort!(
                    runtime,
                    line.nf(&runtime.core.vars.split_fs, &mut runtime.core.regexes),
                    "nf:"
                );
                line.join_cols(start, end, &sep, nf, |s| runtime::escape_tsv(&s))
            }),
            "join_tsv:"
        );
        mem::transmute::<Str, U128>(res)
    })
}

pub(crate) unsafe extern "C" fn join_cols(
    runtime: *mut c_void,
    start: Int,
    end: Int,
    sep: *mut U128,
) -> U128 {
    guard_panic(stringify!(join_cols), || {
        let runtime = &mut *(runtime as *mut Runtime);
        let res = try_abort!(
            runtime,
            with_input!(&mut runtime.input_data, |(line, _)| {
                let nf = try_abort!(
                    runtime,
                    line.nf(&runtime.core.vars.split_fs, &mut runtime.core.regexes),
                    "nf:"
                );
                line.join_cols(start, end, &*(sep as *mut Str), nf, |s| s)
            }),
            "join_cols:"
        );
        mem::transmute::<Str, U128>(res)
    })
}

pub(crate) unsafe extern "C" fn to_upper_ascii(s: *mut U128) -> U128 {
    guard_panic(stringify!(to_upper_ascii), || {
        let res = (*(s as *mut Str as *const Str)).to_upper_ascii();
        mem::transmute::<Str, U128>(res)
    })
}

pub(crate) unsafe extern "C" fn to_lower_ascii(s: *mut U128) -> U128 {
    guard_panic(stringify!(to_lower_ascii), || {
        let res = (*(s as *mut Str as *const Str)).to_lower_ascii();
        mem::transmute::<Str, U128>(res)
    })
}

pub(crate) unsafe extern "C" fn fend(s: *mut U128) -> U128 {
    guard_panic(stringify!(fend), || {
        let res = (*(s as *mut Str as *const Str)).fend();
        mem::transmute::<Str, U128>(res)
    })
}

pub(crate) unsafe extern "C" fn decimal(
    op: Int,
    a: *mut U128,
    b: *mut U128,
    c: *mut U128,
    d: *mut U128,
) -> U128 {
    guard_panic(stringify!(decimal), || {
        let op = crate::runtime::decimal::DecOp::from_code(op).expect("invalid decimal op");
        let a = &*(a as *mut Str);
        let b = &*(b as *mut Str);
        let c = &*(c as *mut Str);
        let d = &*(d as *mut Str);
        let text = crate::runtime::decimal::eval(
            op,
            &a.as_str(),
            &b.as_str(),
            &c.as_str(),
            &d.as_str(),
        );
        mem::transmute::<Str, U128>(Str::from(text))
    })
}

pub(crate) unsafe extern "C" fn dec_cmp(a: *mut U128, b: *mut U128) -> Int {
    guard_panic(stringify!(dec_cmp), || {
        let a = &*(a as *mut Str);
        let b = &*(b as *mut Str);
        crate::runtime::decimal::cmp(&a.as_str(), &b.as_str())
    })
}

pub(crate) unsafe extern "C" fn eval_int_context(
    formula: *mut U128,
    context: *mut c_void,
) -> Float {
    guard_panic(stringify!(eval_int_context), || {
        let formula = &*(formula as *mut Str);
        let context = mem::transmute::<*mut c_void, StrMap<Int>>(context);
        let result = math_util::eval_int_context(&formula.as_str(), &context);
        mem::forget(context);
        result
    })
}

pub(crate) unsafe extern "C" fn eval_float_context(
    formula: *mut U128,
    context: *mut c_void,
) -> Float {
    guard_panic(stringify!(eval_float_context), || {
        let formula = &*(formula as *mut Str);
        let context = mem::transmute::<*mut c_void, StrMap<Float>>(context);
        let result = math_util::eval_float_context(&formula.as_str(), &context);
        mem::forget(context);
        result
    })
}

pub(crate) unsafe extern "C" fn eval_context(formula: *mut U128, context: *mut c_void) -> Float {
    guard_panic(stringify!(eval_context), || {
        let formula = &*(formula as *mut Str);
        let context = mem::transmute::<*mut c_void, StrMap<Str>>(context);
        let result = math_util::eval_context(&formula.as_str(), &context);
        mem::forget(context);
        result
    })
}

pub(crate) unsafe extern "C" fn eval(formula: *mut U128) -> Float {
    guard_panic(stringify!(eval), || {
        let formula = &*(formula as *mut Str);
        math_util::eval(&formula.as_str())
    })
}

pub(crate) unsafe extern "C" fn mkbool(text: *mut U128) -> Int {
    guard_panic(stringify!(mkbool), || {
        let text = &*(text as *mut Str);
        math_util::mkbool(&text.as_str()) as Int
    })
}

pub(crate) unsafe extern "C" fn mkpass(len: Int) -> U128 {
    guard_panic(stringify!(mkpass), || {
        let password = or_fail(string_util::generate_password(len));
        mem::transmute::<Str, U128>(Str::from(password))
    })
}

pub(crate) unsafe extern "C" fn url(s: *mut U128) -> *mut c_void {
    guard_panic(stringify!(url), || {
        let url_obj = (*(s as *mut Str as *const Str)).url();
        mem::transmute::<StrMap<Str>, *mut c_void>(url_obj)
    })
}

pub(crate) unsafe extern "C" fn record(src: *mut U128) -> *mut c_void {
    guard_panic(stringify!(record), || {
        let src = &*(src as *mut Str);
        let arr_obj = string_util::record(&src.as_text()).unescape_text();
        mem::transmute::<StrMap<Str>, *mut c_void>(arr_obj)
    })
}

pub(crate) unsafe extern "C" fn message(src: *mut U128) -> *mut c_void {
    guard_panic(stringify!(message), || {
        let src = &*(src as *mut Str);
        let arr_obj = string_util::message(&src.as_text()).unescape_text();
        mem::transmute::<StrMap<Str>, *mut c_void>(arr_obj)
    })
}

pub(crate) unsafe extern "C" fn grok(
    text: *mut U128,
    pattern: *mut U128,
    defs: *mut U128,
) -> *mut c_void {
    guard_panic(stringify!(grok), || {
        let text = &*(text as *mut Str);
        let pattern = &*(pattern as *mut Str);
        let defs = &*(defs as *mut Str);
        let arr_obj = string_util::grok(&text.as_text(), &pattern.as_text(), &defs.as_text())
            .unescape_text();
        mem::transmute::<StrMap<Str>, *mut c_void>(arr_obj)
    })
}

pub(crate) unsafe extern "C" fn pairs(
    src: *mut U128,
    pair_sep: *mut U128,
    kv_sep: *mut U128,
) -> *mut c_void {
    guard_panic(stringify!(pairs), || {
        let src = &*(src as *mut Str);
        let pair_sep = &*(pair_sep as *mut Str);
        let kv_sep = &*(kv_sep as *mut Str);
        let arr_obj = string_util::pairs(&src.as_text(), &pair_sep.as_text(), &kv_sep.as_text())
            .unescape_text();
        mem::transmute::<StrMap<Str>, *mut c_void>(arr_obj)
    })
}

pub(crate) unsafe extern "C" fn semver(s: *mut U128) -> *mut c_void {
    guard_panic(stringify!(semver), || {
        let src = &*(s as *mut Str);
        let version_obj = math_util::semver(&src.as_str());
        mem::transmute::<StrMap<Str>, *mut c_void>(version_obj)
    })
}

pub(crate) unsafe extern "C" fn path(s: *mut U128) -> *mut c_void {
    guard_panic(stringify!(path), || {
        let s = &*(s as *mut Str);
        let path_obj = os_util::path(&s.as_str());
        mem::transmute::<StrMap<Str>, *mut c_void>(path_obj)
    })
}

pub(crate) unsafe extern "C" fn data_url(src: *mut U128) -> *mut c_void {
    guard_panic(stringify!(data_url), || {
        let src = &*(src as *mut Str);
        let url_obj = encoding::data_url(&src.as_str());
        mem::transmute::<StrMap<Str>, *mut c_void>(url_obj)
    })
}

pub(crate) unsafe extern "C" fn datetime(timestamp: *mut U128) -> *mut c_void {
    guard_panic(stringify!(datetime), || {
        let timestamp = &*(timestamp as *mut Str);
        let result = date_time::datetime(&timestamp.as_str());
        mem::transmute::<StrMap<Int>, *mut c_void>(result)
    })
}

pub(crate) unsafe extern "C" fn type_of_array() -> U128 {
    guard_panic(stringify!(type_of_array), || {
        mem::transmute::<Str, U128>(Str::from("array"))
    })
}

pub(crate) unsafe extern "C" fn type_of_number() -> U128 {
    guard_panic(stringify!(type_of_number), || {
        mem::transmute::<Str, U128>(Str::from("number"))
    })
}

/// `typeof` of a string that cannot be a strnum: still "dataframe" for a table handle, which
/// may have gone through a concatenation, `sprintf` or `substr`, as in the interpreter.
pub(crate) unsafe extern "C" fn type_of_string(text: *mut U128) -> U128 {
    guard_panic(stringify!(type_of_string), || {
        let text = &*(text as *mut Str);
        let res = if text.with_bytes(crate::runtime::df::is_handle) {
            "dataframe"
        } else {
            "string"
        };
        mem::transmute::<Str, U128>(Str::from(res))
    })
}

pub(crate) unsafe extern "C" fn type_of_strnum(text: *mut U128) -> U128 {
    guard_panic(stringify!(type_of_strnum), || {
        let text = &*(text as *mut Str);
        let res = if text
            .with_bytes(crate::runtime::compare::looks_numeric)
            .is_some()
        {
            "strnum"
        } else if text.with_bytes(crate::runtime::df::is_handle) {
            "dataframe"
        } else {
            "string"
        };
        mem::transmute::<Str, U128>(Str::from(res))
    })
}

pub(crate) unsafe extern "C" fn type_of_unassigned() -> U128 {
    guard_panic(stringify!(type_of_unassigned), || {
        mem::transmute::<Str, U128>(Str::from("unassigned"))
    })
}

pub(crate) unsafe extern "C" fn is_array_true() -> Int {
    guard_panic(stringify!(is_array_true), || 1)
}

pub(crate) unsafe extern "C" fn is_array_false() -> Int {
    guard_panic(stringify!(is_array_false), || 0)
}

pub(crate) unsafe extern "C" fn is_int_true() -> Int {
    guard_panic(stringify!(is_int_true), || 1)
}

pub(crate) unsafe extern "C" fn is_int_false() -> Int {
    guard_panic(stringify!(is_int_false), || 0)
}

pub(crate) unsafe extern "C" fn is_str_int(text: *mut U128) -> Int {
    guard_panic(stringify!(is_str_int), || {
        let text = &*(text as *mut Str);
        if math_util::is_str_int(&text.as_str()) {
            1
        } else {
            0
        }
    })
}

pub(crate) unsafe extern "C" fn is_num_true() -> Int {
    guard_panic(stringify!(is_num_true), || 1)
}

pub(crate) unsafe extern "C" fn is_num_false() -> Int {
    guard_panic(stringify!(is_num_false), || 0)
}

pub(crate) unsafe extern "C" fn is_str_num(text: *mut U128) -> Int {
    guard_panic(stringify!(is_str_num), || {
        let text = &*(text as *mut Str);
        if math_util::is_str_num(&text.as_str()) {
            1
        } else {
            0
        }
    })
}

pub(crate) unsafe extern "C" fn is_format(format: *mut U128, text: *mut U128) -> Int {
    guard_panic(stringify!(is_format), || {
        let format = &*(format as *mut Str);
        let text = &*(text as *mut Str);
        string_util::is_format(&format.as_str(), &text.as_str())
    })
}

pub(crate) unsafe extern "C" fn is_null(text: *mut U128) -> Int {
    guard_panic(stringify!(is_null), || {
        (*(text as *mut Str)).with_bytes(runtime::str_escape::is_null) as Int
    })
}

pub(crate) unsafe extern "C" fn shlex(text: *mut U128) -> *mut c_void {
    guard_panic(stringify!(shlex), || {
        let text = &*(text as *mut Str);
        let res = math_util::shlex(&text.as_text()).unescape_text();
        mem::transmute::<IntMap<Str>, *mut c_void>(res)
    })
}

pub(crate) unsafe extern "C" fn tuple(text: *mut U128) -> *mut c_void {
    guard_panic(stringify!(tuple), || {
        let text = &*(text as *mut Str);
        let res = math_util::tuple(&text.as_text()).unescape_text();
        mem::transmute::<IntMap<Str>, *mut c_void>(res)
    })
}

pub(crate) unsafe extern "C" fn flags(text: *mut U128) -> *mut c_void {
    guard_panic(stringify!(flags), || {
        let text = &*(text as *mut Str);
        let res = math_util::flags(&text.as_text()).unescape_keys(|v| v);
        mem::transmute::<StrMap<Int>, *mut c_void>(res)
    })
}

pub(crate) unsafe extern "C" fn parse_array(text: *mut U128) -> *mut c_void {
    guard_panic(stringify!(parse_array), || {
        let text = &*(text as *mut Str);
        let res = math_util::parse_array(&text.as_text()).unescape_text();
        mem::transmute::<IntMap<Str>, *mut c_void>(res)
    })
}

pub(crate) unsafe extern "C" fn hex2rgb(text: *mut U128) -> *mut c_void {
    guard_panic(stringify!(hex2rgb), || {
        let text = &*(text as *mut Str);
        let res = math_util::hex2rgb(&text.as_str());
        mem::transmute::<IntMap<Int>, *mut c_void>(res)
    })
}

pub(crate) unsafe extern "C" fn rgb2hex(red: Int, green: Int, blue: Int) -> U128 {
    guard_panic(stringify!(rgb2hex), || {
        let res = math_util::rgb2hex(red, green, blue);
        mem::transmute::<Str, U128>(Str::from(res))
    })
}

pub(crate) unsafe extern "C" fn variant(s: *mut U128) -> *mut c_void {
    guard_panic(stringify!(variant), || {
        let src = &*(s as *mut Str);
        let version_obj = math_util::variant(&src.as_text()).unescape_text();
        mem::transmute::<StrMap<Str>, *mut c_void>(version_obj)
    })
}

pub(crate) unsafe extern "C" fn func(text: *mut U128) -> *mut c_void {
    guard_panic(stringify!(func), || {
        let text = &*(text as *mut Str);
        let res = string_util::func(&text.as_text()).unescape_text();
        mem::transmute::<IntMap<Str>, *mut c_void>(res)
    })
}

pub(crate) unsafe extern "C" fn sqlite_query(
    db_path: *mut U128,
    sql: *mut U128,
    params: *mut c_void,
) -> *mut c_void {
    guard_panic(stringify!(sqlite_query), || {
        let db_path = &*(db_path as *mut Str);
        let sql = &*(sql as *mut Str);
        let params = mem::transmute::<*mut c_void, IntMap<Str>>(params);
        let res = runtime::sqlite::sqlite_query(&db_path.as_str(), &sql.as_str(), &params);
        mem::forget(params);
        mem::transmute::<IntMap<Str>, *mut c_void>(res)
    })
}

pub(crate) unsafe extern "C" fn sqlite_execute(
    db_path: *mut U128,
    sql: *mut U128,
    params: *mut c_void,
) -> Int {
    guard_panic(stringify!(sqlite_execute), || {
        let db_path = &*(db_path as *mut Str);
        let sql = &*(sql as *mut Str);
        let params = mem::transmute::<*mut c_void, IntMap<Str>>(params);
        let res = runtime::sqlite::sqlite_execute(&db_path.as_str(), &sql.as_str(), &params);
        mem::forget(params);
        res
    })
}

pub(crate) unsafe extern "C" fn mysql_query(
    db_url: *mut U128,
    sql: *mut U128,
    params: *mut c_void,
) -> *mut c_void {
    guard_panic(stringify!(mysql_query), || {
        let db_url = &*(db_url as *mut Str);
        let sql = &*(sql as *mut Str);
        let params = mem::transmute::<*mut c_void, IntMap<Str>>(params);
        let res = runtime::mysql::mysql_query(&db_url.as_str(), &sql.as_str(), &params);
        mem::forget(params);
        mem::transmute::<IntMap<Str>, *mut c_void>(res)
    })
}

pub(crate) unsafe extern "C" fn mysql_execute(
    db_url: *mut U128,
    sql: *mut U128,
    params: *mut c_void,
) -> Int {
    guard_panic(stringify!(mysql_execute), || {
        let db_url = &*(db_url as *mut Str);
        let sql = &*(sql as *mut Str);
        let params = mem::transmute::<*mut c_void, IntMap<Str>>(params);
        let res = runtime::mysql::mysql_execute(&db_url.as_str(), &sql.as_str(), &params);
        mem::forget(params);
        res
    })
}

pub(crate) unsafe extern "C" fn pg_query(
    db_url: *mut U128,
    sql: *mut U128,
    params: *mut c_void,
) -> *mut c_void {
    guard_panic(stringify!(pg_query), || {
        let db_url = &*(db_url as *mut Str);
        let sql = &*(sql as *mut Str);
        let params = mem::transmute::<*mut c_void, IntMap<Str>>(params);
        let res = runtime::postgres::pg_query(&db_url.as_str(), &sql.as_str(), &params);
        mem::forget(params);
        mem::transmute::<IntMap<Str>, *mut c_void>(res)
    })
}

pub(crate) unsafe extern "C" fn pg_execute(
    db_url: *mut U128,
    sql: *mut U128,
    params: *mut c_void,
) -> Int {
    guard_panic(stringify!(pg_execute), || {
        let db_url = &*(db_url as *mut Str);
        let sql = &*(sql as *mut Str);
        let params = mem::transmute::<*mut c_void, IntMap<Str>>(params);
        let res = runtime::postgres::pg_execute(&db_url.as_str(), &sql.as_str(), &params);
        mem::forget(params);
        res
    })
}

pub(crate) unsafe extern "C" fn from_json(src: *mut U128) -> *mut c_void {
    guard_panic(stringify!(from_json), || {
        let json_text = &*(src as *mut Str);
        let json_obj = runtime::json::from_json(&json_text.as_str());
        mem::transmute::<StrMap<Str>, *mut c_void>(json_obj)
    })
}

pub(crate) unsafe extern "C" fn json_flatten(src: *mut U128) -> *mut c_void {
    guard_panic(stringify!(json_flatten), || {
        let json_text = &*(src as *mut Str);
        let flat = runtime::json::json_flatten(&json_text.as_str());
        mem::transmute::<StrMap<Str>, *mut c_void>(flat)
    })
}

pub(crate) unsafe extern "C" fn map_int_int_to_json(arr: *mut c_void) -> U128 {
    guard_panic(stringify!(map_int_int_to_json), || {
        let obj = mem::transmute::<*mut c_void, IntMap<Int>>(arr);
        let json_text = runtime::json::map_int_int_to_json(&obj);
        mem::forget(obj);
        mem::transmute::<Str, U128>(Str::from(json_text))
    })
}

/// An array of numbers as an array of strings, the numbers as exact text (see
/// `numfmt::exact_str_map`).
macro_rules! exact_str_map_fn {
    ($name:ident, $from:ty, $to:ty, $conv:ident) => {
        pub(crate) unsafe extern "C" fn $name(arr: *mut c_void) -> *mut c_void {
            guard_panic(stringify!($name), || {
                let arr = mem::transmute::<*mut c_void, $from>(arr);
                let res: $to = runtime::numfmt::$conv(&arr);
                mem::forget(arr);
                mem::transmute::<$to, *mut c_void>(res)
            })
        }
    };
}

exact_str_map_fn!(map_int_int_to_strs, IntMap<Int>, IntMap<Str>, exact_str_map_int);
exact_str_map_fn!(map_int_float_to_strs, IntMap<Float>, IntMap<Str>, exact_str_map_float);
exact_str_map_fn!(map_str_int_to_strs, StrMap<Int>, StrMap<Str>, exact_str_map_int);
exact_str_map_fn!(map_str_float_to_strs, StrMap<Float>, StrMap<Str>, exact_str_map_float);

pub(crate) unsafe extern "C" fn map_int_float_to_json(arr: *mut c_void) -> U128 {
    guard_panic(stringify!(map_int_float_to_json), || {
        let obj = mem::transmute::<*mut c_void, IntMap<Float>>(arr);
        let json_text = runtime::json::map_int_float_to_json(&obj);
        mem::forget(obj);
        mem::transmute::<Str, U128>(Str::from(json_text))
    })
}

pub(crate) unsafe extern "C" fn map_int_str_to_json(arr: *mut c_void) -> U128 {
    guard_panic(stringify!(map_int_str_to_json), || {
        let obj = mem::transmute::<*mut c_void, IntMap<Str>>(arr);
        let json_text = runtime::json::map_int_str_to_json(&obj);
        mem::forget(obj);
        mem::transmute::<Str, U128>(Str::from(json_text))
    })
}

pub(crate) unsafe extern "C" fn map_str_int_to_json(arr: *mut c_void) -> U128 {
    guard_panic(stringify!(map_str_int_to_json), || {
        let obj = mem::transmute::<*mut c_void, StrMap<Int>>(arr);
        let json_text = runtime::json::map_str_int_to_json(&obj);
        mem::forget(obj);
        mem::transmute::<Str, U128>(Str::from(json_text))
    })
}

pub(crate) unsafe extern "C" fn map_str_float_to_json(arr: *mut c_void) -> U128 {
    guard_panic(stringify!(map_str_float_to_json), || {
        let obj = mem::transmute::<*mut c_void, StrMap<Float>>(arr);
        let json_text = runtime::json::map_str_float_to_json(&obj);
        mem::forget(obj);
        mem::transmute::<Str, U128>(Str::from(json_text))
    })
}

pub(crate) unsafe extern "C" fn map_str_str_to_json(arr: *mut c_void) -> U128 {
    guard_panic(stringify!(map_str_str_to_json), || {
        let obj = mem::transmute::<*mut c_void, StrMap<Str>>(arr);
        let json_text = runtime::json::map_str_str_to_json(&obj);
        mem::forget(obj);
        mem::transmute::<Str, U128>(Str::from(json_text))
    })
}

pub(crate) unsafe extern "C" fn str_to_json(text: *mut U128) -> U128 {
    guard_panic(stringify!(str_to_json), || {
        let text = &*(text as *mut Str);
        let json_text = runtime::json::str_to_json(&text.as_str());
        mem::transmute::<Str, U128>(Str::from(json_text))
    })
}

pub(crate) unsafe extern "C" fn int_to_json(num: Int) -> U128 {
    guard_panic(stringify!(int_to_json), || {
        mem::transmute::<Str, U128>(Str::from(num.to_string()))
    })
}

pub(crate) unsafe extern "C" fn float_to_json(num: Float) -> U128 {
    guard_panic(stringify!(float_to_json), || {
        mem::transmute::<Str, U128>(Str::from(runtime::json::float_to_json(num)))
    })
}

pub(crate) unsafe extern "C" fn null_to_json() -> U128 {
    guard_panic(stringify!(null_to_json), || {
        mem::transmute::<Str, U128>(Str::from("null"))
    })
}

pub(crate) unsafe extern "C" fn json_value(json_text: *mut U128, json_path: *mut U128) -> U128 {
    guard_panic(stringify!(json_value), || {
        let json_text = &*(json_text as *mut Str);
        let json_path = &*(json_path as *mut Str);
        let value = runtime::json::json_value(&json_text.as_str(), &json_path.as_str());
        mem::transmute::<Str, U128>(Str::from(value))
    })
}

pub(crate) unsafe extern "C" fn json_has(json_text: *mut U128, key: *mut U128) -> Int {
    guard_panic(stringify!(json_has), || {
        let json_text = &*(json_text as *mut Str);
        let key = &*(key as *mut Str);
        runtime::json::json_has(&json_text.as_str(), &key.as_str())
    })
}

pub(crate) unsafe extern "C" fn json_get(json_text: *mut U128, key: *mut U128) -> U128 {
    guard_panic(stringify!(json_get), || {
        let json_text = &*(json_text as *mut Str);
        let key = &*(key as *mut Str);
        let value = runtime::json::json_get(&json_text.as_str(), &key.as_str());
        mem::transmute::<Str, U128>(Str::from(value))
    })
}

pub(crate) unsafe extern "C" fn json_set(
    json_text: *mut U128,
    key: *mut U128,
    value: *mut U128,
) -> U128 {
    guard_panic(stringify!(json_set), || {
        let json_text = &*(json_text as *mut Str);
        let key = &*(key as *mut Str);
        let value = &*(value as *mut Str);
        let res = runtime::json::json_set(&json_text.as_str(), &key.as_str(), &value.as_str());
        mem::transmute::<Str, U128>(Str::from(res))
    })
}

pub(crate) unsafe extern "C" fn json_del(json_text: *mut U128, key: *mut U128) -> U128 {
    guard_panic(stringify!(json_del), || {
        let json_text = &*(json_text as *mut Str);
        let key = &*(key as *mut Str);
        let res = runtime::json::json_del(&json_text.as_str(), &key.as_str());
        mem::transmute::<Str, U128>(Str::from(res))
    })
}

pub(crate) unsafe extern "C" fn json_query(
    json_text: *mut U128,
    json_path: *mut U128,
) -> *mut c_void {
    guard_panic(stringify!(json_query), || {
        let json_text = &*(json_text as *mut Str);
        let json_path = &*(json_path as *mut Str);
        let res = runtime::json::json_query(&json_text.as_str(), &json_path.as_str());
        mem::transmute::<IntMap<Str>, *mut c_void>(res)
    })
}

pub(crate) unsafe extern "C" fn html_value(html_text: *mut U128, selector: *mut U128) -> U128 {
    guard_panic(stringify!(html_value), || {
        let html_text = &*(html_text as *mut Str);
        let json_path = &*(selector as *mut Str);
        let value = runtime::html::html_value(&html_text.as_str(), &json_path.as_str());
        mem::transmute::<Str, U128>(Str::from(value))
    })
}

pub(crate) unsafe extern "C" fn html_query(
    html_text: *mut U128,
    selector: *mut U128,
) -> *mut c_void {
    guard_panic(stringify!(html_query), || {
        let html_text = &*(html_text as *mut Str);
        let selector = &*(selector as *mut Str);
        let res = runtime::html::html_query(&html_text.as_str(), &selector.as_str());
        mem::transmute::<IntMap<Str>, *mut c_void>(res)
    })
}

pub(crate) unsafe extern "C" fn xml_value(xml_text: *mut U128, xpath: *mut U128) -> U128 {
    guard_panic(stringify!(xml_value), || {
        let xml_text = &*(xml_text as *mut Str);
        let xpath = &*(xpath as *mut Str);
        let value = runtime::html::xml_value(&xml_text.as_str(), &xpath.as_str());
        mem::transmute::<Str, U128>(Str::from(value))
    })
}

pub(crate) unsafe extern "C" fn xml_query(xml_text: *mut U128, xpath: *mut U128) -> *mut c_void {
    guard_panic(stringify!(xml_query), || {
        let xml_text = &*(xml_text as *mut Str);
        let xpath = &*(xpath as *mut Str);
        let res = runtime::html::xml_query(&xml_text.as_str(), &xpath.as_str());
        mem::transmute::<IntMap<Str>, *mut c_void>(res)
    })
}

pub(crate) unsafe extern "C" fn dump_map_int_int(arr: *mut c_void) {
    guard_panic(stringify!(dump_map_int_int), || {
        let obj = mem::transmute::<*mut c_void, IntMap<Int>>(arr);
        let json_text = runtime::json::map_int_int_to_json(&obj);
        mem::forget(obj);
        eprintln!("MapIntInt: {}", json_text);
    })
}

pub(crate) unsafe extern "C" fn dump_map_int_float(arr: *mut c_void) {
    guard_panic(stringify!(dump_map_int_float), || {
        let obj = mem::transmute::<*mut c_void, IntMap<Float>>(arr);
        let json_text = runtime::json::map_int_float_to_json(&obj);
        mem::forget(obj);
        eprintln!("MapIntFloat: {}", json_text);
    })
}

pub(crate) unsafe extern "C" fn dump_map_int_str(arr: *mut c_void) {
    guard_panic(stringify!(dump_map_int_str), || {
        let obj = mem::transmute::<*mut c_void, IntMap<Str>>(arr);
        let json_text = runtime::json::map_int_str_to_json(&obj);
        mem::forget(obj);
        eprintln!("MapIntStr: {}", json_text);
    })
}

pub(crate) unsafe extern "C" fn dump_map_str_int(arr: *mut c_void) {
    guard_panic(stringify!(dump_map_str_int), || {
        let obj = mem::transmute::<*mut c_void, StrMap<Int>>(arr);
        let json_text = runtime::json::map_str_int_to_json(&obj);
        mem::forget(obj);
        eprintln!("MapStrInt: {}", json_text);
    })
}

pub(crate) unsafe extern "C" fn dump_map_str_float(arr: *mut c_void) {
    guard_panic(stringify!(dump_map_str_float), || {
        let obj = mem::transmute::<*mut c_void, StrMap<Float>>(arr);
        let json_text = runtime::json::map_str_float_to_json(&obj);
        mem::forget(obj);
        eprintln!("MapStrFloat: {}", json_text);
    })
}

pub(crate) unsafe extern "C" fn dump_map_str_str(arr: *mut c_void) {
    guard_panic(stringify!(dump_map_str_str), || {
        let obj = mem::transmute::<*mut c_void, StrMap<Str>>(arr);
        let json_text = runtime::json::map_str_str_to_json(&obj);
        mem::forget(obj);
        eprintln!("MapStrStr: {}", json_text);
    })
}

pub(crate) unsafe extern "C" fn dump_str(text: *mut U128) {
    guard_panic(stringify!(dump_str), || {
        let text = &*(text as *mut Str);
        eprintln!("Str: {}", text.as_str());
    })
}

pub(crate) unsafe extern "C" fn dump_int(num: Int) {
    guard_panic(stringify!(dump_int), || {
        eprintln!("Int: {}", num);
    })
}

pub(crate) unsafe extern "C" fn dump_float(num: Float) {
    guard_panic(stringify!(dump_float), || {
        eprintln!("Float: {}", num);
    })
}

pub(crate) unsafe extern "C" fn dump_null() {
    guard_panic(stringify!(dump_null), || eprintln!("Null"))
}

// asort(src, dst, how): one intrinsic per pair of map types with the same value type. `src` and
// `dst` may be the same map; `strnum` is whether string values may be strnums.
macro_rules! asort_intrinsics {
    ($([$name:ident, $src_map:ty, $dst_map:ty]),*) => {
        $(
            #[allow(unused_variables)]
            pub(crate) unsafe extern "C" fn $name(
                runtime: *mut c_void,
                src: *mut c_void,
                dst: *mut c_void,
                strnum: Int,
                how: *mut c_void,
            ) -> Int {
                guard_panic(stringify!($name), || {
                    let runtime = &mut *(runtime as *mut Runtime);
                    let src = mem::transmute::<*mut c_void, $src_map>(src);
                    let dst = mem::transmute::<*mut c_void, $dst_map>(dst);
                    let how = &*(how as *mut Str);
                    let res = match math_util::asort(&src, &dst, strnum != 0, how) {
                        Ok(n) => n,
                        Err(e) => fail!(runtime, "{}", e),
                    };
                    mem::forget(src);
                    mem::forget(dst);
                    res
                })
            }
        )*
    };
}

asort_intrinsics!(
    [asort_intint_intint, IntMap<Int>, IntMap<Int>],
    [asort_intint_strint, IntMap<Int>, StrMap<Int>],
    [asort_strint_intint, StrMap<Int>, IntMap<Int>],
    [asort_strint_strint, StrMap<Int>, StrMap<Int>],
    [asort_intfloat_intfloat, IntMap<Float>, IntMap<Float>],
    [asort_intfloat_strfloat, IntMap<Float>, StrMap<Float>],
    [asort_strfloat_intfloat, StrMap<Float>, IntMap<Float>],
    [asort_strfloat_strfloat, StrMap<Float>, StrMap<Float>],
    [asort_intstr_intstr, IntMap<Str>, IntMap<Str>],
    [asort_intstr_strstr, IntMap<Str>, StrMap<Str>],
    [asort_strstr_intstr, StrMap<Str>, IntMap<Str>],
    [asort_strstr_strstr, StrMap<Str>, StrMap<Str>]
);

// asorti(src, dst, how): one intrinsic per pair of a map type and a map type with string values.
macro_rules! asorti_intrinsics {
    ($([$name:ident, $src_map:ty, $dst_map:ty]),*) => {
        $(
            #[allow(unused_variables)]
            pub(crate) unsafe extern "C" fn $name(
                runtime: *mut c_void,
                src: *mut c_void,
                dst: *mut c_void,
                how: *mut c_void,
            ) -> Int {
                guard_panic(stringify!($name), || {
                    let runtime = &mut *(runtime as *mut Runtime);
                    let src = mem::transmute::<*mut c_void, $src_map>(src);
                    let dst = mem::transmute::<*mut c_void, $dst_map>(dst);
                    let how = &*(how as *mut Str);
                    let res = match runtime::sorted_in::asorti(&src, &dst, how) {
                        Ok(n) => n,
                        Err(e) => fail!(runtime, "{}", e),
                    };
                    mem::forget(src);
                    mem::forget(dst);
                    res
                })
            }
        )*
    };
}

asorti_intrinsics!(
    [asorti_intint_intstr, IntMap<Int>, IntMap<Str>],
    [asorti_intint_strstr, IntMap<Int>, StrMap<Str>],
    [asorti_intfloat_intstr, IntMap<Float>, IntMap<Str>],
    [asorti_intfloat_strstr, IntMap<Float>, StrMap<Str>],
    [asorti_intstr_intstr, IntMap<Str>, IntMap<Str>],
    [asorti_intstr_strstr, IntMap<Str>, StrMap<Str>],
    [asorti_strint_intstr, StrMap<Int>, IntMap<Str>],
    [asorti_strint_strstr, StrMap<Int>, StrMap<Str>],
    [asorti_strfloat_intstr, StrMap<Float>, IntMap<Str>],
    [asorti_strfloat_strstr, StrMap<Float>, StrMap<Str>],
    [asorti_strstr_intstr, StrMap<Str>, IntMap<Str>],
    [asorti_strstr_strstr, StrMap<Str>, StrMap<Str>]
);

// split(s, arr, pat, seps) and patsplit(s, arr, re, seps): one intrinsic per pair of key types
// of `arr` and `seps`.
macro_rules! split_seps_intrinsics {
    ($([$name:ident, $arr_map:ty, $seps_map:ty, $patsplit:expr]),*) => {
        $(
            pub(crate) unsafe extern "C" fn $name(
                runtime: *mut c_void,
                to_split: *mut c_void,
                arr: *mut c_void,
                pat: *mut c_void,
                seps: *mut c_void,
            ) -> Int {
                guard_panic(stringify!($name), || {
                    let runtime = &mut *(runtime as *mut Runtime);
                    let arr = mem::transmute::<*mut c_void, $arr_map>(arr);
                    let seps = mem::transmute::<*mut c_void, $seps_map>(seps);
                    let to_split = &*(to_split as *mut Str);
                    let pat = &*(pat as *mut Str);
                    let res = match runtime.core.regexes.split_seps_maps(pat, to_split, &arr, &seps, $patsplit) {
                        Ok(n) => n,
                        Err(e) => fail!(runtime, "{}", e),
                    };
                    mem::forget((arr, seps));
                    res
                })
            }
        )*
    };
}

split_seps_intrinsics!(
    [split_seps_int_int, IntMap<Str>, IntMap<Str>, false],
    [split_seps_int_str, IntMap<Str>, StrMap<Str>, false],
    [split_seps_str_int, StrMap<Str>, IntMap<Str>, false],
    [split_seps_str_str, StrMap<Str>, StrMap<Str>, false],
    [patsplit_int_int, IntMap<Str>, IntMap<Str>, true],
    [patsplit_int_str, IntMap<Str>, StrMap<Str>, true],
    [patsplit_str_int, StrMap<Str>, IntMap<Str>, true],
    [patsplit_str_str, StrMap<Str>, StrMap<Str>, true]
);

// split(s, arr, re, seps) and patsplit(s, arr, re, seps) with a constant-folded regex.
macro_rules! split_seps_const_intrinsics {
    ($([$name:ident, $arr_map:ty, $seps_map:ty, $patsplit:expr]),*) => {
        $(
            pub(crate) unsafe extern "C" fn $name(
                _runtime: *mut c_void,
                to_split: *mut c_void,
                arr: *mut c_void,
                pat: *mut c_void,
                seps: *mut c_void,
            ) -> Int {
                guard_panic(stringify!($name), || {
                    let arr = mem::transmute::<*mut c_void, $arr_map>(arr);
                    let seps = mem::transmute::<*mut c_void, $seps_map>(seps);
                    let to_split = &*(to_split as *mut Str);
                    let pat = &*(pat as *const AwkRegex);
                    let res =
                        RegexCache::split_seps_maps_const(pat, to_split, &arr, &seps, $patsplit);
                    mem::forget((arr, seps));
                    res
                })
            }
        )*
    };
}

split_seps_const_intrinsics!(
    [split_seps_const_int_int, IntMap<Str>, IntMap<Str>, false],
    [split_seps_const_int_str, IntMap<Str>, StrMap<Str>, false],
    [split_seps_const_str_int, StrMap<Str>, IntMap<Str>, false],
    [split_seps_const_str_str, StrMap<Str>, StrMap<Str>, false],
    [patsplit_const_int_int, IntMap<Str>, IntMap<Str>, true],
    [patsplit_const_int_str, IntMap<Str>, StrMap<Str>, true],
    [patsplit_const_str_int, StrMap<Str>, IntMap<Str>, true],
    [patsplit_const_str_str, StrMap<Str>, StrMap<Str>, true]
);

pub(crate) unsafe extern "C" fn map_int_int_join(arr: *mut c_void, sep: *mut U128) -> U128 {
    guard_panic(stringify!(map_int_int_join), || {
        let arr = mem::transmute::<*mut c_void, IntMap<Int>>(arr);
        let sep = &*(sep as *mut Str);
        let res = math_util::map_int_int_join(&arr, &sep.as_str());
        mem::forget(arr);
        let res = Str::from(res);
        mem::transmute::<Str, U128>(res)
    })
}

pub(crate) unsafe extern "C" fn map_int_float_join(arr: *mut c_void, sep: *mut U128) -> U128 {
    guard_panic(stringify!(map_int_float_join), || {
        let arr = mem::transmute::<*mut c_void, IntMap<Float>>(arr);
        let sep = &*(sep as *mut Str);
        let res = math_util::map_int_float_join(&arr, &sep.as_str());
        mem::forget(arr);
        let res = Str::from(res);
        mem::transmute::<Str, U128>(res)
    })
}

pub(crate) unsafe extern "C" fn map_int_str_join(arr: *mut c_void, sep: *mut U128) -> U128 {
    guard_panic(stringify!(map_int_str_join), || {
        let arr = mem::transmute::<*mut c_void, IntMap<Str>>(arr);
        let sep = &*(sep as *mut Str);
        let res = math_util::map_int_str_join(&arr, &sep.as_str());
        mem::forget(arr);
        let res = Str::from(res);
        mem::transmute::<Str, U128>(res)
    })
}

pub(crate) unsafe extern "C" fn map_int_int_max(arr: *mut c_void) -> Int {
    guard_panic(stringify!(map_int_int_max), || {
        let arr = mem::transmute::<*mut c_void, IntMap<Int>>(arr);
        let result = math_util::map_int_int_max(&arr);
        mem::forget(arr);
        result
    })
}

pub(crate) unsafe extern "C" fn map_int_float_max(arr: *mut c_void) -> Float {
    guard_panic(stringify!(map_int_float_max), || {
        let arr = mem::transmute::<*mut c_void, IntMap<Float>>(arr);
        let result = math_util::map_int_float_max(&arr);
        mem::forget(arr);
        result
    })
}

pub(crate) unsafe extern "C" fn map_int_int_min(arr: *mut c_void) -> Int {
    guard_panic(stringify!(map_int_int_min), || {
        let arr = mem::transmute::<*mut c_void, IntMap<Int>>(arr);
        let result = math_util::map_int_int_min(&arr);
        mem::forget(arr);
        result
    })
}

pub(crate) unsafe extern "C" fn map_int_float_min(arr: *mut c_void) -> Float {
    guard_panic(stringify!(map_int_float_min), || {
        let arr = mem::transmute::<*mut c_void, IntMap<Float>>(arr);
        let result = math_util::map_int_float_min(&arr);
        mem::forget(arr);
        result
    })
}

/// `_sum` of an int array; fails with the integer overflow error of `+` when the sum leaves the
/// 64-bit range.
// Under cfg(test) `fail!` panics without using `rt`.
#[cfg_attr(test, allow(unused_variables))]
pub(crate) unsafe extern "C" fn map_int_int_sum(rt: *mut c_void, arr: *mut c_void) -> Int {
    guard_panic(stringify!(map_int_int_sum), || {
        let arr = mem::transmute::<*mut c_void, IntMap<Int>>(arr);
        let result = math_util::map_int_int_sum(&arr);
        mem::forget(arr);
        match result {
            Some(x) => x,
            None => fail!(rt, "{}", runtime::INT_OVERFLOW_MSG),
        }
    })
}

pub(crate) unsafe extern "C" fn map_int_float_sum(arr: *mut c_void) -> Float {
    guard_panic(stringify!(map_int_float_sum), || {
        let arr = mem::transmute::<*mut c_void, IntMap<Float>>(arr);
        let result = math_util::map_int_float_sum(&arr);
        mem::forget(arr);
        result
    })
}

// _median/_quantile/_var/_stddev/_mode, _count_distinct and _top: one intrinsic per map type.
macro_rules! array_stats_intrinsics {
    ($([$stat:ident, $distinct:ident, $top:ident, $arg:ident, $map:ty]),*) => {
        $(
            pub(crate) unsafe extern "C" fn $arg(map: *mut c_void, dir: Int) -> U128 {
                guard_panic(stringify!($arg), || {
                    let map = mem::transmute::<*mut c_void, $map>(map);
                    let res = runtime::array_stats::arg_ext(&map, dir);
                    mem::forget(map);
                    mem::transmute::<Str, U128>(res)
                })
            }

            pub(crate) unsafe extern "C" fn $stat(map: *mut c_void, kind: Int, q: Float) -> Float {
                guard_panic(stringify!($stat), || {
                    let map = mem::transmute::<*mut c_void, $map>(map);
                    let res = runtime::array_stats::array_stat(&map, kind, q);
                    mem::forget(map);
                    res
                })
            }

            pub(crate) unsafe extern "C" fn $distinct(map: *mut c_void) -> Int {
                guard_panic(stringify!($distinct), || {
                    let map = mem::transmute::<*mut c_void, $map>(map);
                    let res = runtime::array_stats::count_distinct(&map);
                    mem::forget(map);
                    res
                })
            }

            pub(crate) unsafe extern "C" fn $top(map: *mut c_void, k: Int) -> *mut c_void {
                guard_panic(stringify!($top), || {
                    let map = mem::transmute::<*mut c_void, $map>(map);
                    let res = runtime::array_stats::top(&map, k);
                    mem::forget(map);
                    mem::transmute::<IntMap<Str>, *mut c_void>(res)
                })
            }
        )*
    };
}

array_stats_intrinsics!(
    [array_stat_int_int, count_distinct_int_int, top_int_int, arg_ext_int_int, IntMap<Int>],
    [array_stat_int_float, count_distinct_int_float, top_int_float, arg_ext_int_float, IntMap<Float>],
    [array_stat_int_str, count_distinct_int_str, top_int_str, arg_ext_int_str, IntMap<Str>],
    [array_stat_str_int, count_distinct_str_int, top_str_int, arg_ext_str_int, StrMap<Int>],
    [array_stat_str_float, count_distinct_str_float, top_str_float, arg_ext_str_float, StrMap<Float>],
    [array_stat_str_str, count_distinct_str_str, top_str_str, arg_ext_str_str, StrMap<Str>]
);

pub(crate) unsafe extern "C" fn map_int_float_mean(arr: *mut c_void) -> Float {
    guard_panic(stringify!(map_int_float_mean), || {
        let arr = mem::transmute::<*mut c_void, IntMap<Float>>(arr);
        let result = math_util::map_int_float_mean(&arr);
        mem::forget(arr);
        result
    })
}

pub(crate) unsafe extern "C" fn from_csv(src: *mut U128) -> *mut c_void {
    guard_panic(stringify!(from_csv), || {
        let csv_text = &*(src as *mut Str);
        let csv_obj = runtime::csv::from_csv(&csv_text.as_str());
        mem::transmute::<IntMap<Str>, *mut c_void>(csv_obj)
    })
}

pub(crate) unsafe extern "C" fn map_int_int_to_csv(arr: *mut c_void) -> U128 {
    guard_panic(stringify!(map_int_int_to_csv), || {
        let obj = mem::transmute::<*mut c_void, IntMap<Int>>(arr);
        let csv_text = runtime::csv::map_int_int_to_csv(&obj);
        mem::forget(obj);
        mem::transmute::<Str, U128>(Str::from(csv_text))
    })
}

pub(crate) unsafe extern "C" fn map_int_float_to_csv(arr: *mut c_void) -> U128 {
    guard_panic(stringify!(map_int_float_to_csv), || {
        let obj = mem::transmute::<*mut c_void, IntMap<Float>>(arr);
        let csv_text = runtime::csv::map_int_float_to_csv(&obj);
        mem::forget(obj);
        mem::transmute::<Str, U128>(Str::from(csv_text))
    })
}

pub(crate) unsafe extern "C" fn map_int_str_to_csv(arr: *mut c_void) -> U128 {
    guard_panic(stringify!(map_int_str_to_csv), || {
        let obj = mem::transmute::<*mut c_void, IntMap<Str>>(arr);
        let csv_text = runtime::csv::map_int_str_to_csv(&obj);
        mem::forget(obj);
        mem::transmute::<Str, U128>(Str::from(csv_text))
    })
}

pub(crate) unsafe extern "C" fn http_get(url: *mut U128, headers: *mut c_void) -> *mut c_void {
    guard_panic(stringify!(http_get), || {
        let url = &*(url as *mut Str);
        let headers = mem::transmute::<*mut c_void, StrMap<Str>>(headers);
        let resp = network::http_get(&url.as_str(), &headers);
        mem::forget(headers);
        mem::transmute::<StrMap<Str>, *mut c_void>(resp)
    })
}

pub(crate) unsafe extern "C" fn http_post(
    url: *mut U128,
    headers: *mut c_void,
    body: *mut U128,
) -> *mut c_void {
    guard_panic(stringify!(http_post), || {
        let url = &*(url as *mut Str);
        let body = &*(body as *mut Str);
        let headers = mem::transmute::<*mut c_void, StrMap<Str>>(headers);
        let resp = network::http_post(&url.as_str(), &headers, body);
        mem::forget(headers);
        mem::transmute::<StrMap<Str>, *mut c_void>(resp)
    })
}

pub(crate) unsafe extern "C" fn send_mail(
    from: *mut U128,
    to: *mut U128,
    subject: *mut U128,
    body: *mut U128,
    url: *mut U128,
) {
    guard_panic(stringify!(send_mail), || {
        let from = &*(from as *mut Str);
        let to = &*(to as *mut Str);
        let subject = &*(subject as *mut Str);
        let body = &*(body as *mut Str);
        let url = &*(url as *mut Str);
        network::send_mail(
            &from.as_str(),
            &to.as_str(),
            &subject.as_str(),
            &body.as_str(),
            &url.as_str(),
        );
    })
}

pub(crate) unsafe extern "C" fn s3_get(bucket: *mut U128, object_name: *mut U128) -> U128 {
    guard_panic(stringify!(s3_get), || {
        let bucket = &*(bucket as *mut Str);
        let object_name = &*(object_name as *mut Str);
        let body = runtime::s3::s3_get(&bucket.as_str(), &object_name.as_str());
        let res = Str::from(body);
        mem::transmute::<Str, U128>(res)
    })
}

pub(crate) unsafe extern "C" fn s3_put(
    bucket: *mut U128,
    object_name: *mut U128,
    body: *mut U128,
) -> U128 {
    guard_panic(stringify!(s3_put), || {
        let bucket = &*(bucket as *mut Str);
        let object_name = &*(object_name as *mut Str);
        let body = &*(body as *mut Str);
        let etag = runtime::s3::s3_put(&bucket.as_str(), &object_name.as_str(), &body.as_str());
        let res = Str::from(etag);
        mem::transmute::<Str, U128>(res)
    })
}

pub(crate) unsafe extern "C" fn set_col(runtime: *mut c_void, col: Int, s: *mut c_void) {
    guard_panic(stringify!(set_col), || {
        let runtime = &mut *(runtime as *mut Runtime);
        let s = &*(s as *mut Str);
        if let Err(e) = with_input!(&mut runtime.input_data, |(line, _)| line.set_col(
            col,
            s,
            &runtime.core.vars.split_fs,
            &mut runtime.core.regexes,
        )) {
            fail!(runtime, "{}", e);
        }
    })
}

pub(crate) unsafe extern "C" fn str_len(s: *mut c_void) -> usize {
    guard_panic(stringify!(str_len), || {
        let s = &*(s as *mut Str);
        s.bytes_len()
    })
}

pub(crate) unsafe extern "C" fn len_str(s: *mut c_void) -> usize {
    guard_panic(stringify!(len_str), || {
        let s = &*(s as *mut Str);
        s.len()
    })
}

pub(crate) unsafe extern "C" fn starts_with_const(
    s1: *mut c_void,
    base: *const u8,
    len: Int,
) -> Int {
    guard_panic(stringify!(starts_with_const), || {
        debug_assert!(len >= 0);
        let other = slice::from_raw_parts(base, len as usize);
        let s1 = &*(s1 as *const Str);
        let s1_bytes = &*s1.get_bytes();
        ((s1_bytes.len() >= other.len()) && &s1_bytes[..other.len()] == other) as Int
    })
}

pub(crate) unsafe extern "C" fn concat(s1: *mut c_void, s2: *mut c_void) -> U128 {
    guard_panic(stringify!(concat), || {
        let s1 = &*(s1 as *mut Str);
        let s2 = &*(s2 as *mut Str);
        let res = Str::concat(s1.clone(), s2.clone());
        mem::transmute::<Str, U128>(res)
    })
}

pub(crate) unsafe extern "C" fn concat_n(args: *mut usize, num_args: Int) -> U128 {
    guard_panic(stringify!(concat_n), || {
        let pieces: &[&Str] =
            slice::from_raw_parts(args as *const usize as *const &Str, num_args as usize);
        mem::transmute::<Str, U128>(Str::concat_n(pieces))
    })
}

pub(crate) unsafe extern "C" fn match_pat(
    runtime: *mut c_void,
    s: *mut c_void,
    pat: *mut c_void,
) -> Int {
    guard_panic(stringify!(match_pat), || {
        let runtime = runtime as *mut Runtime;
        let s = &*(s as *mut Str);
        let pat = &*(pat as *mut Str);
        let res = try_abort!(
            runtime,
            (*runtime).core.is_match_regex(s, pat),
            "match_pat:"
        );
        res as Int
    })
}

pub(crate) unsafe extern "C" fn match_const_pat(s: *mut c_void, pat: *mut c_void) -> Int {
    guard_panic(stringify!(match_const_pat), || {
        let s = &*(s as *mut Str);
        let pat = &*(pat as *const AwkRegex);
        RegexCache::program_regex_match(pat, s) as Int
    })
}

pub(crate) unsafe extern "C" fn match_pat_loc(
    runtime: *mut c_void,
    s: *mut c_void,
    pat: *mut c_void,
) -> Int {
    guard_panic(stringify!(match_pat_loc), || {
        let runtime = runtime as *mut Runtime;
        let s = &*(s as *mut Str);
        let pat = &*(pat as *mut Str);
        let res = try_abort!(
            runtime,
            (*runtime).core.match_regex(s, pat),
            "match_pat_loc:"
        );
        res as Int
    })
}

pub(crate) unsafe extern "C" fn match_const_pat_loc(
    runtime: *mut c_void,
    s: *mut c_void,
    pat: *mut c_void,
) -> Int {
    guard_panic(stringify!(match_const_pat_loc), || {
        let runtime = runtime as *mut Runtime;
        let s = &*(s as *mut Str);
        let pat = &*(pat as *const AwkRegex);
        try_abort!(
            runtime,
            (*runtime).core.match_const_regex(s, pat),
            "match_const_pat_loc:"
        )
    })
}

pub(crate) unsafe extern "C" fn substr_index(s: *mut U128, t: *mut U128) -> Int {
    guard_panic(stringify!(substr_index), || {
        let s = &*(s as *mut Str);
        let t = &*(t as *mut Str);
        runtime::string_search::index_substr(/*needle*/ t, /*haystack*/ s)
    })
}

pub(crate) unsafe extern "C" fn substr_last_index(s: *mut U128, t: *mut U128) -> Int {
    guard_panic(stringify!(substr_last_index), || {
        let s = &*(s as *mut Str);
        let t = &*(t as *mut Str);
        runtime::string_search::last_index_substr(/*needle*/ t, /*haystack*/ s)
    })
}

pub(crate) unsafe extern "C" fn subst_first(
    runtime: *mut c_void,
    pat: *mut U128,
    s: *mut U128,
    in_s: *mut U128,
) -> Int {
    guard_panic(stringify!(subst_first), || {
        let runtime = &mut *(runtime as *mut Runtime);
        let s = &*(s as *mut Str);
        let pat = &*(pat as *mut Str);
        let in_s = &mut *(in_s as *mut Str);
        let (subbed, new) = try_abort!(
            runtime,
            runtime
                .core
                .regexes
                .with_search(pat, in_s, |re| in_s.subst_first(re, s))
        );
        *in_s = subbed;
        new as Int
    })
}

pub(crate) unsafe extern "C" fn subst_all(
    runtime: *mut c_void,
    pat: *mut U128,
    s: *mut U128,
    in_s: *mut U128,
) -> Int {
    guard_panic(stringify!(subst_all), || {
        let runtime = &mut *(runtime as *mut Runtime);
        let s = &mut *(s as *mut Str);
        let pat = &*(pat as *mut Str);
        let in_s = &mut *(in_s as *mut Str);
        let (subbed, nsubs) = try_abort!(
            runtime,
            runtime
                .core
                .regexes
                .with_search(pat, in_s, |re| in_s.subst_all(re, s))
        );
        *in_s = subbed;
        nsubs
    })
}

pub(crate) unsafe extern "C" fn gen_subst(
    runtime: *mut c_void,
    pat: *mut U128,
    s: *mut U128,
    how: *mut U128,
    in_s: *mut U128,
) -> U128 {
    guard_panic(stringify!(gen_subst), || {
        let runtime = &mut *(runtime as *mut Runtime);
        let s = &mut *(s as *mut Str);
        let pat = &*(pat as *mut Str);
        let how = &*(how as *mut Str);
        let in_s = &mut *(in_s as *mut Str);
        let subbed = try_abort!(
            runtime,
            runtime
                .core
                .regexes
                .with_search(pat, in_s, |re| in_s.gen_subst_dynamic(re, s, how))
        );
        mem::transmute::<Str, U128>(subbed)
    })
}

pub(crate) unsafe extern "C" fn subst_first_const(
    _runtime: *mut c_void,
    pat: *mut c_void,
    s: *mut U128,
    in_s: *mut U128,
) -> Int {
    guard_panic(stringify!(subst_first_const), || {
        let s = &*(s as *mut Str);
        let pat = &*(pat as *const AwkRegex);
        let in_s = &mut *(in_s as *mut Str);
        let (subbed, new) = in_s.subst_first(pat, s);
        *in_s = subbed;
        new as Int
    })
}

pub(crate) unsafe extern "C" fn subst_all_const(
    _runtime: *mut c_void,
    pat: *mut c_void,
    s: *mut U128,
    in_s: *mut U128,
) -> Int {
    guard_panic(stringify!(subst_all_const), || {
        let s = &*(s as *mut Str);
        let pat = &*(pat as *const AwkRegex);
        let in_s = &mut *(in_s as *mut Str);
        let (subbed, nsubs) = in_s.subst_all(pat, s);
        *in_s = subbed;
        nsubs
    })
}

pub(crate) unsafe extern "C" fn gen_subst_const(
    _runtime: *mut c_void,
    pat: *mut c_void,
    s: *mut U128,
    how: *mut U128,
    in_s: *mut U128,
) -> U128 {
    guard_panic(stringify!(gen_subst_const), || {
        let s = &*(s as *mut Str);
        let pat = &*(pat as *const AwkRegex);
        let how = &*(how as *mut Str);
        let in_s = &*(in_s as *mut Str);
        mem::transmute::<Str, U128>(in_s.gen_subst_dynamic(pat, s, how))
    })
}

pub(crate) unsafe extern "C" fn escape_csv(s: *mut U128) -> U128 {
    guard_panic(stringify!(escape_csv), || {
        mem::transmute::<Str, U128>(runtime::escape_csv(&*(s as *mut Str)))
    })
}

pub(crate) unsafe extern "C" fn escape_tsv(s: *mut U128) -> U128 {
    guard_panic(stringify!(escape_tsv), || {
        mem::transmute::<Str, U128>(runtime::escape_tsv(&*(s as *mut Str)))
    })
}

pub(crate) unsafe extern "C" fn substr(base: *mut U128, l: Int, r: Int) -> U128 {
    guard_panic(stringify!(substr), || {
        let base = &*(base as *mut Str);
        let res = runtime::string_util::substr(base, l, r);
        mem::transmute::<Str, U128>(res)
    })
}

pub(crate) unsafe extern "C" fn char_at(text: *mut U128, index: Int) -> U128 {
    guard_panic(stringify!(char_at), || {
        let text = &*(text as *mut Str);
        // Indexes start at 1; out-of-range indexes yield "" like substr.
        let res = if index <= 0 {
            Str::default()
        } else {
            text.char_at((index - 1) as usize)
        };
        mem::transmute::<Str, U128>(res)
    })
}

pub(crate) unsafe extern "C" fn chars(s: *mut U128) -> *mut c_void {
    guard_panic(stringify!(chars), || {
        let url_obj = (*(s as *mut Str as *const Str)).chars();
        mem::transmute::<IntMap<Str>, *mut c_void>(url_obj)
    })
}

pub(crate) unsafe extern "C" fn last_part(s: *mut U128, sep: *mut U128) -> U128 {
    guard_panic(stringify!(last_part), || {
        let s = &*(s as *mut Str);
        let sep = &*(sep as *mut Str);
        let res = Str::from_text(string_util::last_part(&s.as_text(), &sep.as_text()));
        mem::transmute::<Str, U128>(res)
    })
}

pub(crate) unsafe extern "C" fn ref_str(s: *mut c_void) {
    guard_panic(stringify!(ref_str), || {
        mem::forget((*(s as *mut Str)).clone())
    })
}

// This is a "slow path" drop, used by cranelift only for the time being.
pub(crate) unsafe extern "C" fn drop_str(s: *mut U128) {
    guard_panic(stringify!(drop_str), || {
        std::ptr::drop_in_place(s as *mut Str)
    })
}

pub(crate) unsafe extern "C" fn drop_str_slow(s: *mut U128, tag: u64) {
    guard_panic(stringify!(drop_str_slow), || {
        (*(s as *mut Str)).drop_with_tag(tag)
    })
}

unsafe fn ref_map_generic<K, V>(m: *mut c_void) {
    mem::forget(mem::transmute::<&*mut c_void, &runtime::SharedMap<K, V>>(&m).clone())
}

unsafe fn drop_map_generic<K, V>(m: *mut c_void) {
    let map_ref = mem::transmute::<*mut c_void, runtime::SharedMap<K, V>>(m);
    debug_assert!(std::rc::Rc::strong_count(&map_ref.0) > 0);
    mem::drop(map_ref)
}

// XXX: relying on this doing the same thing regardless of type. We probably want a custom Rc to
// guarantee this.

pub(crate) unsafe extern "C" fn ref_map(m: *mut c_void) {
    guard_panic(stringify!(ref_map), || ref_map_generic::<Int, Str>(m))
}

pub(crate) unsafe extern "C" fn int_to_str(i: Int) -> U128 {
    guard_panic(stringify!(int_to_str), || {
        mem::transmute::<Str, U128>(runtime::convert::<Int, Str>(i))
    })
}

pub(crate) unsafe extern "C" fn float_to_str(f: Float) -> U128 {
    guard_panic(stringify!(float_to_str), || {
        mem::transmute::<Str, U128>(runtime::convert::<Float, Str>(f))
    })
}

pub(crate) unsafe extern "C" fn float_to_str_ofmt(f: Float) -> U128 {
    guard_panic(stringify!(float_to_str_ofmt), || {
        mem::transmute::<Str, U128>(Str::from_float_output(f))
    })
}

pub(crate) unsafe extern "C" fn float_to_str_exact(f: Float) -> U128 {
    guard_panic(stringify!(float_to_str_exact), || {
        mem::transmute::<Str, U128>(Str::from(runtime::numfmt::float_to_text(f)))
    })
}

pub(crate) unsafe extern "C" fn str_to_int(s: *mut c_void) -> Int {
    guard_panic(stringify!(str_to_int), || {
        let s = &*(s as *mut Str);
        s.with_bytes(runtime::str_to_int)
    })
}

pub(crate) unsafe extern "C" fn float_to_bits(f: Float) -> Int {
    math_util::float_to_bits(f)
}

pub(crate) unsafe extern "C" fn complement(i: Int) -> Int {
    crate::builtins::complement(i)
}

pub(crate) unsafe extern "C" fn hex_str_to_int(s: *mut c_void) -> Int {
    guard_panic(stringify!(hex_str_to_int), || {
        let s = &*(s as *mut Str);
        s.with_bytes(runtime::hextoi)
    })
}

pub(crate) unsafe extern "C" fn str_to_float(s: *mut c_void) -> Float {
    guard_panic(stringify!(str_to_float), || {
        let s = &*(s as *mut Str);
        s.with_bytes(runtime::str_to_num)
    })
}

pub(crate) unsafe extern "C" fn load_var_str(rt: *mut c_void, var: usize) -> U128 {
    guard_panic(stringify!(load_var_str), || {
        let runtime = &mut *(rt as *mut Runtime);
        if let Ok(var) = Variable::try_from(var) {
            let res = try_abort!(runtime, runtime.core.vars.load_str(var));
            mem::transmute::<Str, U128>(res)
        } else {
            fail!(runtime, "invalid variable code={}", var)
        }
    })
}

pub(crate) unsafe extern "C" fn store_var_str(rt: *mut c_void, var: usize, s: *mut c_void) {
    guard_panic(stringify!(store_var_str), || {
        let runtime = &mut *(rt as *mut Runtime);
        if let Ok(var) = Variable::try_from(var) {
            let s = (*(s as *mut Str)).clone();
            // As in awk, a new FS (or RS) applies from the next record: split the current one
            // with the old separator first, as fields are split lazily.
            if let Variable::FS | Variable::RS = var {
                try_abort!(
                    runtime,
                    with_input!(&mut runtime.input_data, |(line, _)| line
                        .split_now(&runtime.core.vars.split_fs, &mut runtime.core.regexes))
                );
            }
            // A record whose fields were assigned is rebuilt with the old OFS.
            if let Variable::OFS = var {
                try_abort!(
                    runtime,
                    with_input!(&mut runtime.input_data, |(line, _)| line.rebuild_now(
                        &runtime.core.vars.split_fs,
                        &runtime.core.vars.ofs,
                        &mut runtime.core.regexes
                    ))
                );
            }
            try_abort!(runtime, runtime.core.vars.store_str(var, s))
        } else {
            fail!(runtime, "invalid variable code={}", var)
        }
    })
}

pub(crate) unsafe extern "C" fn load_var_int(rt: *mut c_void, var: usize) -> Int {
    guard_panic(stringify!(load_var_int), || {
        let runtime = &mut *(rt as *mut Runtime);
        if let Ok(var) = Variable::try_from(var) {
            if let Variable::NF = var {
                runtime.core.vars.nf = match with_input!(&mut runtime.input_data, |(line, _)| line
                    .nf(&runtime.core.vars.split_fs, &mut runtime.core.regexes))
                {
                    Ok(nf) => nf as Int,
                    Err(e) => fail!(runtime, "{}", e),
                };
            }
            try_abort!(runtime, runtime.core.vars.load_int(var))
        } else {
            fail!(runtime, "invalid variable code={}", var)
        }
    })
}

pub(crate) unsafe extern "C" fn store_var_int(rt: *mut c_void, var: usize, i: Int) {
    guard_panic(stringify!(store_var_int), || {
        let runtime = &mut *(rt as *mut Runtime);
        if let Ok(var) = Variable::try_from(var) {
            if let Variable::NF = var {
                // Assigning NF truncates or extends the fields and rebuilds $0.
                try_abort!(
                    runtime,
                    with_input!(&mut runtime.input_data, |(line, _)| line.set_nf(
                        i,
                        &runtime.core.vars.split_fs,
                        &mut runtime.core.regexes
                    ))
                );
            }
            try_abort!(runtime, runtime.core.vars.store_int(var, i));
        } else {
            fail!(runtime, "invalid variable code={}", var)
        }
    })
}

pub(crate) unsafe extern "C" fn load_var_intmap(rt: *mut c_void, var: usize) -> *mut c_void {
    guard_panic(stringify!(load_var_intmap), || {
        let runtime = &mut *(rt as *mut Runtime);
        if let Ok(var) = Variable::try_from(var) {
            let res = try_abort!(runtime, runtime.core.vars.load_intmap(var));
            mem::transmute::<IntMap<_>, *mut c_void>(res)
        } else {
            fail!(runtime, "invalid variable code={}", var)
        }
    })
}

pub(crate) unsafe extern "C" fn store_var_intmap(rt: *mut c_void, var: usize, map: *mut c_void) {
    guard_panic(stringify!(store_var_intmap), || {
        let runtime = &mut *(rt as *mut Runtime);
        if let Ok(var) = Variable::try_from(var) {
            let map = mem::transmute::<*mut c_void, IntMap<Str>>(map);
            try_abort!(runtime, runtime.core.vars.store_intmap(var, map.clone()));
            mem::forget(map);
        } else {
            fail!(runtime, "invalid variable code={}", var)
        }
    })
}

pub(crate) unsafe extern "C" fn load_var_strmap(rt: *mut c_void, var: usize) -> *mut c_void {
    guard_panic(stringify!(load_var_strmap), || {
        let runtime = &mut *(rt as *mut Runtime);
        if let Ok(var) = Variable::try_from(var) {
            let res = try_abort!(runtime, runtime.core.vars.load_strmap(var));
            mem::transmute::<StrMap<_>, *mut c_void>(res)
        } else {
            fail!(runtime, "invalid variable code={}", var)
        }
    })
}

pub(crate) unsafe extern "C" fn load_var_strstrmap(rt: *mut c_void, var: usize) -> *mut c_void {
    guard_panic(stringify!(load_var_strstrmap), || {
        //todo strstrmap
        let runtime = &mut *(rt as *mut Runtime);
        if let Ok(var) = Variable::try_from(var) {
            let res = try_abort!(runtime, runtime.core.vars.load_strstrmap(var));
            mem::transmute::<StrMap<_>, *mut c_void>(res)
        } else {
            fail!(runtime, "invalid variable code={}", var)
        }
    })
}

pub(crate) unsafe extern "C" fn store_var_strmap(rt: *mut c_void, var: usize, map: *mut c_void) {
    guard_panic(stringify!(store_var_strmap), || {
        let runtime = &mut *(rt as *mut Runtime);
        if let Ok(var) = Variable::try_from(var) {
            let map = mem::transmute::<*mut c_void, StrMap<Int>>(map);
            try_abort!(runtime, runtime.core.vars.store_strmap(var, map.clone()));
            mem::forget(map);
        } else {
            fail!(runtime, "invalid variable code={}", var)
        }
    })
}

pub(crate) unsafe extern "C" fn store_var_strstrmap(rt: *mut c_void, var: usize, map: *mut c_void) {
    guard_panic(stringify!(store_var_strstrmap), || {
        let runtime = &mut *(rt as *mut Runtime);
        if let Ok(var) = Variable::try_from(var) {
            let map = mem::transmute::<*mut c_void, StrMap<Str>>(map);
            try_abort!(runtime, runtime.core.vars.store_strstrmap(var, map.clone()));
            mem::forget(map);
        } else {
            fail!(runtime, "invalid variable code={}", var)
        }
    })
}

macro_rules! str_compare_inner {
    ($name:ident, $op:ident) => {
        pub(crate) unsafe extern "C" fn $name(s1: *mut c_void, s2: *mut c_void) -> Int {
            guard_panic(stringify!($name), || {
                let s1 = &*(s1 as *mut Str);
                let s2 = &*(s2 as *mut Str);
                use runtime::compare::{CmpOp, cmp_bytes};
                s1.with_bytes(|bs1| s2.with_bytes(|bs2| cmp_bytes(CmpOp::$op, bs1, bs2))) as Int
            })
        }
    };
}
macro_rules! str_compare {
    ($($name:ident ($op:ident);)*) => { $( str_compare_inner!($name, $op); )* };
}

str_compare! {
    str_lt(Lt); str_gt(Gt); str_lte(Lte); str_gte(Gte); str_eq(Eq);
}

/// Compare two strings following awk's strnum rules; see runtime::compare.
pub(crate) unsafe extern "C" fn cmp_str_str(s1: *mut c_void, s2: *mut c_void, code: Int) -> Int {
    guard_panic(stringify!(cmp_str_str), || {
        runtime::compare::cmp_str_str(&*(s1 as *mut Str), &*(s2 as *mut Str), code)
    })
}

/// Compare a string and a number following awk's strnum rules; see runtime::compare.
pub(crate) unsafe extern "C" fn cmp_str_num(s: *mut c_void, n: Float, code: Int) -> Int {
    guard_panic(stringify!(cmp_str_num), || {
        runtime::compare::cmp_str_num(&*(s as *mut Str), n, code)
    })
}

pub(crate) unsafe extern "C" fn drop_iter_int(iter: *mut Int, len: usize) {
    if iter.is_null() {
        return;
    }
    guard_panic(stringify!(drop_iter_int), || {
        mem::drop(Box::from_raw(std::ptr::slice_from_raw_parts_mut(iter, len)))
    })
}

pub(crate) unsafe extern "C" fn drop_iter_str(iter: *mut U128, len: usize) {
    if iter.is_null() {
        return;
    }
    guard_panic(stringify!(drop_iter_str), || {
        let p = iter as *mut Str;
        mem::drop(Box::from_raw(std::ptr::slice_from_raw_parts_mut(p, len)))
    })
}

/// Set in a printf argument's type code when the (string) argument may be a strnum.
pub(crate) const STRNUM_ARG: u32 = 1 << 16;

unsafe fn wrap_args<'a>(
    _rt: &mut Runtime<'a>,
    args: *mut usize,
    tys: *mut u32,
    num_args: Int,
) -> SmallVec<FormatArg<'a>> {
    let mut format_args = SmallVec::with_capacity(num_args as usize);
    for i in 0..num_args {
        let ty_code = *tys.offset(i as isize);
        let strnum = ty_code & STRNUM_ARG != 0;
        let ty_code = ty_code & !STRNUM_ARG;
        let arg = *(args.offset(i as isize));
        let ty = if let Ok(ty) = Ty::try_from(ty_code) {
            ty
        } else {
            fail!(
                _rt,
                "invalid type code passed to printf_impl_file: {}",
                ty_code
            )
        };
        let typed_arg: FormatArg = match ty {
            Ty::Int => (arg as Int).into(),
            Ty::Float => Float::from_bits(arg as u64).into(),
            Ty::Str => {
                let s = (*std::ptr::with_exposed_provenance::<Str>(arg)).clone();
                if strnum {
                    FormatArg::Strnum(s)
                } else {
                    s.into()
                }
            }
            Ty::Null => FormatArg::Null,
            _ => fail!(
                _rt,
                "invalid format arg {:?} (this should have been caught earlier)",
                ty
            ),
        };
        format_args.push(typed_arg);
    }
    format_args
}

pub(crate) unsafe extern "C" fn print_all_stdout(rt: *mut c_void, args: *mut usize, num_args: Int) {
    guard_panic(stringify!(print_all_stdout), || {
        let args_wrapped: &[&Str] =
            slice::from_raw_parts(args as *const usize as *const &Str, num_args as usize);
        let rt = rt as *mut Runtime;
        try_silent_abort!(rt, (*rt).core.write_files.write_all(args_wrapped, None))
    })
}

pub(crate) unsafe extern "C" fn print_all_file(
    rt: *mut c_void,
    args: *mut usize,
    num_args: Int,
    output: *const U128,
    append: Int,
) {
    guard_panic(stringify!(print_all_file), || {
        let args_wrapped: &[&Str] =
            slice::from_raw_parts(args as *const usize as *const &Str, num_args as usize);
        let rt = rt as *mut Runtime;
        let output_wrapped = Some((
            &*(output as *mut Str),
            try_abort!(rt, FileSpec::try_from(append)),
        ));

        // Failing to open the output is fatal; write errors exit silently.
        try_abort!(rt, (*rt).core.write_files.check_output(output_wrapped));
        try_silent_abort!(
            rt,
            (*rt)
                .core
                .write_files
                .write_all(args_wrapped, output_wrapped)
        )
    })
}

pub(crate) unsafe extern "C" fn printf_impl_file(
    rt: *mut c_void,
    spec: *mut U128,
    args: *mut usize,
    tys: *mut u32,
    num_args: Int,
    output: *mut U128,
    append: Int,
) {
    guard_panic(stringify!(printf_impl_file), || {
        let output_wrapped = Some((
            &*(output as *mut Str),
            try_abort!(rt, FileSpec::try_from(append)),
        ));
        let format_args = wrap_args(&mut *(rt as *mut _), args, tys, num_args);
        let rt = rt as *mut Runtime;
        let core = &mut (*rt).core;
        let text = try_abort!(
            rt,
            core.formats.printf(&*(spec as *mut Str), &format_args[..]),
            "printf:"
        );
        try_abort!(rt, core.write_files.check_output(output_wrapped));
        // Like print, exit silently on write errors.
        try_silent_abort!(rt, core.write_files.write_printf(output_wrapped, text))
    })
}

pub(crate) unsafe extern "C" fn sprintf_impl(
    rt: *mut c_void,
    spec: *mut U128,
    args: *mut usize,
    tys: *mut u32,
    num_args: Int,
) -> U128 {
    guard_panic(stringify!(sprintf_impl), || {
        let rt = &mut *(rt as *mut _);
        let format_args = wrap_args(rt, args, tys, num_args);
        let spec = &*(spec as *mut Str);
        let res = try_abort!(
            rt,
            rt.core.formats.sprintf(spec, &format_args[..]),
            "sprintf:"
        );
        mem::transmute::<Str, U128>(res)
    })
}

pub(crate) unsafe extern "C" fn printf_impl_stdout(
    rt: *mut c_void,
    spec: *mut U128,
    args: *mut usize,
    tys: *mut u32,
    num_args: Int,
) {
    guard_panic(stringify!(printf_impl_stdout), || {
        let format_args = wrap_args(&mut *(rt as *mut _), args, tys, num_args);
        let rt = rt as *mut Runtime;
        let core = &mut (*rt).core;
        let text = try_abort!(
            rt,
            core.formats.printf(&*(spec as *mut Str), &format_args[..]),
            "printf:"
        );
        // Like print, exit silently on write errors (e.g. stdout piped to `head`).
        try_silent_abort!(rt, core.write_files.write_printf(None, text))
    })
}

/// awk's fflush(name): 0 on success, -1 if `name` is not open for output.
pub(crate) unsafe extern "C" fn fflush(rt: *mut c_void, file: *mut U128) -> Int {
    guard_panic(stringify!(fflush), || {
        let rt = rt as *mut Runtime;
        let file = &*(file as *mut Str);
        // Write errors exit silently, as with print.
        try_silent_abort!(rt, (*rt).core.write_files.fflush(file))
    })
}

/// Called by generated code when the divisor of `%` is zero; does not return.
// Under cfg(test) `fail!` panics without using `rt`.
#[cfg_attr(test, allow(unused_variables))]
pub(crate) unsafe extern "C" fn mod_by_zero(rt: *mut c_void, site: Int) {
    guard_panic(stringify!(mod_by_zero), || {
        (*(rt as *mut Runtime)).site = site as u32;
        fail!(rt, "division by zero attempted in `%'")
    })
}

/// Called by generated code when the divisor of `/` is zero; does not return.
// Under cfg(test) `fail!` panics without using `rt`.
#[cfg_attr(test, allow(unused_variables))]
pub(crate) unsafe extern "C" fn div_by_zero(rt: *mut c_void, site: Int) {
    guard_panic(stringify!(div_by_zero), || {
        (*(rt as *mut Runtime)).site = site as u32;
        fail!(rt, "division by zero attempted")
    })
}

/// Called by generated code when integer arithmetic overflows; does not return.
// Under cfg(test) `fail!` panics without using `rt`.
#[cfg_attr(test, allow(unused_variables))]
pub(crate) unsafe extern "C" fn int_overflow(rt: *mut c_void, site: Int) {
    guard_panic(stringify!(int_overflow), || {
        (*(rt as *mut Runtime)).site = site as u32;
        fail!(rt, "{}", runtime::INT_OVERFLOW_MSG)
    })
}

/// Called by generated code when a bitwise function gets a negative value; does not return.
// Under cfg(test) `fail!` panics without using `rt`.
#[cfg_attr(test, allow(unused_variables))]
pub(crate) unsafe extern "C" fn negative_bitwise(rt: *mut c_void, site: Int) {
    guard_panic(stringify!(negative_bitwise), || {
        (*(rt as *mut Runtime)).site = site as u32;
        fail!(rt, "{}", runtime::NEGATIVE_BITWISE_MSG)
    })
}

pub(crate) unsafe extern "C" fn close_file(rt: *mut c_void, file: *mut U128) -> Int {
    guard_panic(stringify!(close_file), || {
        let rt = &mut *(rt as *mut Runtime);
        let file = &*(file as *mut Str);
        let input = with_input!(&mut rt.input_data, |(_, read_files)| read_files.close(file));
        let out = try_abort!(rt, rt.core.write_files.close(file));
        runtime::close_result(out, input)
    })
}

pub(crate) unsafe extern "C" fn _frawk_cos(f: Float) -> Float {
    guard_panic(stringify!(_frawk_cos), || f.cos())
}

pub(crate) unsafe extern "C" fn _frawk_tan(f: Float) -> Float {
    guard_panic(stringify!(_frawk_tan), || f.tan())
}

pub(crate) unsafe extern "C" fn _frawk_asin(f: Float) -> Float {
    guard_panic(stringify!(_frawk_asin), || f.asin())
}

pub(crate) unsafe extern "C" fn _frawk_acos(f: Float) -> Float {
    guard_panic(stringify!(_frawk_acos), || f.acos())
}

pub(crate) unsafe extern "C" fn _frawk_sign(f: Float) -> Float {
    guard_panic(stringify!(_frawk_sign), || crate::builtins::sign(f))
}

pub(crate) unsafe extern "C" fn _frawk_sin(f: Float) -> Float {
    guard_panic(stringify!(_frawk_sin), || f.sin())
}

pub(crate) unsafe extern "C" fn _frawk_log(f: Float) -> Float {
    guard_panic(stringify!(_frawk_log), || f.ln())
}

pub(crate) unsafe extern "C" fn _frawk_log2(f: Float) -> Float {
    guard_panic(stringify!(_frawk_log2), || f.log2())
}

pub(crate) unsafe extern "C" fn _frawk_log10(f: Float) -> Float {
    guard_panic(stringify!(_frawk_log10), || f.log10())
}

pub(crate) unsafe extern "C" fn _frawk_exp(f: Float) -> Float {
    guard_panic(stringify!(_frawk_exp), || f.exp())
}

pub(crate) unsafe extern "C" fn _frawk_abs(f: Float) -> Float {
    guard_panic(stringify!(_frawk_abs), || f.abs())
}

pub(crate) unsafe extern "C" fn _frawk_ceil(f: Float) -> Float {
    guard_panic(stringify!(_frawk_ceil), || f.ceil())
}

pub(crate) unsafe extern "C" fn _frawk_floor(f: Float) -> Float {
    guard_panic(stringify!(_frawk_floor), || f.floor())
}

pub(crate) unsafe extern "C" fn _frawk_round(x: Float, digits: Float) -> Float {
    guard_panic(stringify!(_frawk_round), || {
        crate::builtins::round_digits(x, digits)
    })
}

pub(crate) unsafe extern "C" fn _frawk_atan(f: Float) -> Float {
    guard_panic(stringify!(_frawk_atan), || f.atan())
}

pub(crate) unsafe extern "C" fn _frawk_atan2(x: Float, y: Float) -> Float {
    guard_panic(stringify!(_frawk_atan2), || x.atan2(y))
}

pub(crate) unsafe extern "C" fn _frawk_intdiv0(x: Float, y: Float) -> Float {
    guard_panic(stringify!(_frawk_intdiv0), || {
        crate::builtins::intdiv0(x, y)
    })
}

pub(crate) unsafe extern "C" fn _frawk_pow(x: Float, y: Float) -> Float {
    guard_panic(stringify!(_frawk_pow), || Float::powf(x, y))
}

pub(crate) unsafe extern "C" fn _frawk_fprem(x: Float, y: Float) -> Float {
    guard_panic(stringify!(_frawk_fprem), || math_util::fmod(x, y))
}

// And now for the shenanigans for implementing map operations. There are 48 functions here; we
// have a bunch of macros to handle type-specific operations. Note: we initially had a trait for
// these operations:
//   pub trait InTy {
//       type In;
//       type Out;
//       fn convert_in(x: &Self::In) -> &Self;
//       fn convert_out(x: Self) -> Self::Out;
//   }
// But that didn't end up working out. We had intrinsic functions with parameter types like <Int as
// InTy>::In, which had strange consequences like not being able to take the address of a function.
// We need to take the address of these functions though, because we pass them to generated code.
// Instead, we replicate this trait in the form of macros that match on the input type.

macro_rules! in_ty {
    (Str) => { *mut c_void };
    (Int) => { Int };
    (Float) => { Float };
    (Map) => { *mut c_void };
}

macro_rules! iter_ty {
    (Str) => { *mut c_void };
    (Int) => { *mut Int };
}

macro_rules! out_ty {
    (Str) => {
        U128
    };
    (Int) => {
        Int
    };
    (Float) => {
        Float
    };
    (Map) => { *mut c_void }
}

macro_rules! convert_in {
    (Str, $e:expr) => {
        &*((*$e) as *mut Str)
    };
    (Int, $e:expr) => {
        $e
    };
    (Float, $e:expr) => {
        $e
    };
}

macro_rules! convert_in_val {
    (Str, $e:expr) => {
        (&*($e as *mut Str)).clone()
    };
    (Int, $e:expr) => {
        $e
    };
    (Float, $e:expr) => {
        $e
    };
    (Map, $e:expr) => {
        mem::transmute::<&*mut c_void, &runtime::SharedMap<_, _>>(&$e).clone()
    };
}

macro_rules! convert_out {
    (Str, $e:expr) => {
        mem::transmute::<Str, U128>($e)
    };
    (Int, $e:expr) => {
        $e
    };
    (Float, $e:expr) => {
        $e
    };
    (Map, $e:expr) => {{
        let map: runtime::SharedMap<_, _> = $e;
        mem::transmute::<_, *mut c_void>(map)
    }};
}

macro_rules! map_impl {
    ($ty:ident, $k:tt, $v:tt) => {
        paste! {
            pub(crate) unsafe extern "C" fn [< alloc_ $ty >]() -> *mut c_void {
                guard_panic(stringify!([< alloc_ $ty >]), || {
                    let res: runtime::SharedMap<$k, $v> = Default::default();
                    mem::transmute::<runtime::SharedMap<$k, $v>, *mut c_void>(res)

                })
            }

            pub(crate) unsafe extern "C" fn [< iter_ $ty >](rt: *mut c_void, map: *mut c_void) -> iter_ty!($k) {
                guard_panic(stringify!([< iter_ $ty >]), || {
                    debug_assert!(!map.is_null());
                    let order = try_abort!(
                        rt,
                        (*(rt as *mut Runtime)).core.vars.sorted_in()
                    );
                    let map = mem::transmute::<*mut c_void, runtime::SharedMap<$k, $v>>(map);
                    let iter: Vec<_> = runtime::sorted_in::sorted_keys(&map, order);
                    mem::forget(map);
                    let b = iter.into_boxed_slice();
                    Box::into_raw(b) as _

                })
            }

            pub(crate) unsafe extern "C" fn [<len_ $ty>](map: *mut c_void) -> Int {
                guard_panic(stringify!([<len_ $ty>]), || {
                    debug_assert!(!map.is_null());
                    let map = mem::transmute::<*mut c_void, runtime::SharedMap<$k, $v>>(map);
                    let res = map.len();
                    mem::forget(map);
                    res as Int

                })
            }

            pub(crate) unsafe extern "C" fn [<lookup_ $ty>](map: *mut c_void, k: in_ty!($k)) -> out_ty!($v) {
                guard_panic(stringify!([<lookup_ $ty>]), || {
                    // TODO: this should probably insert the value as well!
                    debug_assert!(!map.is_null());
                    let map = mem::transmute::<*mut c_void, runtime::SharedMap<$k, $v>>(map);
                    let key = convert_in!($k, &k);
                    let res = map.get(key);
                    mem::forget(map);
                    convert_out!($v, res)

                })
            }

            pub(crate) unsafe extern "C" fn [<contains_ $ty>](map: *mut c_void, k: in_ty!($k)) -> Int {
                guard_panic(stringify!([<contains_ $ty>]), || {
                    debug_assert!(!map.is_null());
                    let map = mem::transmute::<*mut c_void, runtime::SharedMap<$k, $v>>(map);
                    let key = convert_in!($k, &k);
                    let res = map.contains(key) as Int;
                    mem::forget(map);
                    res

                })
            }

            pub(crate) unsafe extern "C" fn [<insert_ $ty>](map: *mut c_void, k: in_ty!($k), v: in_ty!($v)) {
                guard_panic(stringify!([<insert_ $ty>]), || {
                    debug_assert!(!map.is_null());
                    let map = mem::transmute::<*mut c_void, runtime::SharedMap<$k, $v>>(map);
                    let key = convert_in!($k, &k);
                    let val = convert_in!($v, &v);
                    map.insert(key.clone(), val.clone());
                    mem::forget(map);

                })
            }

            pub(crate) unsafe extern "C" fn [<delete_ $ty>](map: *mut c_void, k: in_ty!($k)) {
                guard_panic(stringify!([<delete_ $ty>]), || {
                    debug_assert!(!map.is_null());
                    let map = mem::transmute::<*mut c_void, runtime::SharedMap<$k, $v>>(map);
                    let key = convert_in!($k, &k);
                    map.delete(key);
                    mem::forget(map);

                })
            }

            pub(crate) unsafe extern "C" fn [<clear_ $ty>](map: *mut c_void) {
                guard_panic(stringify!([<clear_ $ty>]), || {
                    debug_assert!(!map.is_null());
                    let map = mem::transmute::<*mut c_void, runtime::SharedMap<$k, $v>>(map);
                    map.clear();
                    mem::forget(map);

                })
            }

            pub(crate) unsafe extern "C" fn [<drop_ $ty>](map: *mut c_void) {
                guard_panic(stringify!([<drop_ $ty>]), || {
                    debug_assert!(!map.is_null());
                    drop_map_generic::<$k, $v>(map)

                })
            }

            pub(crate) unsafe extern "C" fn [<inc_int_ $ty>](map: *mut c_void, k: in_ty!($k), by: Int) -> out_ty!($v) {
                guard_panic(stringify!([<inc_int_ $ty>]), || {
                    debug_assert!(!map.is_null());
                    let map = mem::transmute::<*mut c_void, runtime::SharedMap<$k, $v>>(map);
                    let key = convert_in!($k, &k);
                    let res = map.inc_int(key, by);
                    mem::forget(map);
                    convert_out!($v, res)

                })
            }

            pub(crate) unsafe extern "C" fn [<inc_float_ $ty>](map: *mut c_void, k: in_ty!($k), by: Float) -> out_ty!($v) {
                guard_panic(stringify!([<inc_float_ $ty>]), || {
                    debug_assert!(!map.is_null());
                    let map = mem::transmute::<*mut c_void, runtime::SharedMap<$k, $v>>(map);
                    let key = convert_in!($k, &k);
                    let res = map.inc_float(key, by);
                    mem::forget(map);
                    convert_out!($v, res)

                })
            }
        }
    };
}

map_impl!(intint, Int, Int);
map_impl!(intfloat, Int, Float);
map_impl!(intstr, Int, Str);
map_impl!(strint, Str, Int);
map_impl!(strfloat, Str, Float);
map_impl!(strstr, Str, Str);

macro_rules! slot_impl {
    ($name:ident, $ty:tt) => {
        paste! {
            pub(crate) unsafe extern "C" fn [<load_slot_ $name>](runtime: *mut c_void, slot: Int) -> out_ty!($ty) {
                guard_panic(stringify!([<load_slot_ $name>]), || {
                    let runtime = &mut *(runtime as *mut Runtime);
                    convert_out!($ty, runtime.core.[<load_ $name>](slot as usize))

                })
            }

            pub(crate) unsafe extern "C" fn [<store_slot_ $name>](runtime: *mut c_void, slot: Int, v: in_ty!($ty)) {
                guard_panic(stringify!([<store_slot_ $name>]), || {
                    let runtime = &mut *(runtime as *mut Runtime);
                    runtime
                        .core
                        .[<store_ $name>](slot as usize, convert_in_val!($ty, v));

                })
            }
        }
    };
}

slot_impl!(int, Int);
slot_impl!(float, Float);
slot_impl!(str, Str);
slot_impl!(intint, Map);
slot_impl!(intfloat, Map);
slot_impl!(intstr, Map);
slot_impl!(strint, Map);
slot_impl!(strfloat, Map);
slot_impl!(strstr, Map);
