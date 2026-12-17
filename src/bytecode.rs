use std::hash::{Hash, Hasher};
use std::marker::PhantomData;
use std::sync::Arc;

use crate::builtins::{Bitwise, DecOp, DfOp, FloatFunc, TextOp, Variable};
use crate::common::{FileSpec, NumTy};
use crate::compile::{self, Ty};
use crate::interp::{Storage, index, index_mut};
use crate::runtime::{
    self, Float, Int, Str, UniqueStr,
    compare::{CmpOp, StrKind},
};

pub(crate) use crate::interp::Interp;
use crate::runtime::awk_regex::AwkRegex;

#[derive(Copy, Clone, Hash, PartialEq, Eq)]
pub(crate) struct Label(pub usize);

/// The locations (see `parsing::site_of`) of the instructions of a function: each applies from the
/// given instruction up to the next one in the list.
pub(crate) type Sites = Vec<(usize, u32)>;

impl std::fmt::Debug for Label {
    fn fmt(&self, fmt: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(fmt, "@{}", self.0)
    }
}

impl From<usize> for Label {
    fn from(u: usize) -> Label {
        Label(u)
    }
}

pub struct Reg<T>(pub u32, pub PhantomData<fn() -> T>);

impl<T> std::fmt::Debug for Reg<T> {
    fn fmt(&self, fmt: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(fmt, "<{}>", self.0)
    }
}

impl<T> From<u32> for Reg<T> {
    fn from(u: u32) -> Reg<T> {
        assert_ne!(u, compile::UNUSED, "creating an unused register");
        assert_ne!(u, compile::NULL_REG, "creating a null register");
        Reg(u, PhantomData)
    }
}
impl<T> Clone for Reg<T> {
    fn clone(&self) -> Reg<T> {
        *self
    }
}
impl<T> Copy for Reg<T> {}
impl<T> Hash for Reg<T> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.hash(state);
    }
}
impl<T> PartialEq for Reg<T> {
    fn eq(&self, other: &Reg<T>) -> bool {
        self.0 == other.0
    }
}
impl<T> Eq for Reg<T> {}

#[derive(Debug, Clone)]
pub(crate) enum Instr<'a> {
    // By default, instructions have destination first, and src(s) second.
    StoreConstStr(Reg<Str<'a>>, UniqueStr<'a>),
    StoreConstInt(Reg<Int>, Int),
    StoreConstFloat(Reg<Float>, Float),

    // Conversions
    IntToStr(Reg<Str<'a>>, Reg<Int>),
    FloatToStr(Reg<Str<'a>>, Reg<Float>),
    // Like FloatToStr, but formats with OFMT instead of CONVFMT (for print).
    FloatToStrOfmt(Reg<Str<'a>>, Reg<Float>),
    // Like FloatToStr, but in the shortest round-trip form, ignoring CONVFMT (for `dec_*`
    // arguments, which must not lose precision).
    FloatToStrExact(Reg<Str<'a>>, Reg<Float>),
    StrToInt(Reg<Int>, Reg<Str<'a>>),
    HexStrToInt(Reg<Int>, Reg<Str<'a>>),
    FloatToInt(Reg<Int>, Reg<Float>),
    // Two's complement pattern of a number, for the bitwise builtins (see math_util::float_to_bits).
    FloatToBits(Reg<Int>, Reg<Float>),
    IntToFloat(Reg<Float>, Reg<Int>),
    StrToFloat(Reg<Float>, Reg<Str<'a>>),

    // Assignment
    // Note, for now we do not support iterator moves. Iterators own their own copy of an array,
    // and there is no reason we should be emitting movs for them.
    Mov(Ty, NumTy, NumTy),

    AllocMap(Ty, NumTy),

    // Math
    AddInt(Reg<Int>, Reg<Int>, Reg<Int>),
    AddFloat(Reg<Float>, Reg<Float>, Reg<Float>),
    MulFloat(Reg<Float>, Reg<Float>, Reg<Float>),
    MulInt(Reg<Int>, Reg<Int>, Reg<Int>),
    Div(Reg<Float>, Reg<Float>, Reg<Float>),
    Pow(Reg<Float>, Reg<Float>, Reg<Float>),
    MinusFloat(Reg<Float>, Reg<Float>, Reg<Float>),
    MinusInt(Reg<Int>, Reg<Int>, Reg<Int>),
    ModFloat(Reg<Float>, Reg<Float>, Reg<Float>),
    ModInt(Reg<Int>, Reg<Int>, Reg<Int>),
    Not(Reg<Int>, Reg<Int>),
    // `!s`: whether the string is false, i.e. empty or, if it may be a strnum (the flag), a
    // number equal to zero.
    NotStr(Reg<Int>, Reg<Str<'a>>, bool),
    NegInt(Reg<Int>, Reg<Int>),
    NegFloat(Reg<Float>, Reg<Float>),
    Float1(FloatFunc, Reg<Float>, Reg<Float>),
    Float2(FloatFunc, Reg<Float>, Reg<Float>, Reg<Float>),
    Int1(Bitwise, Reg<Int>, Reg<Int>),
    Int2(Bitwise, Reg<Int>, Reg<Int>, Reg<Int>),
    Rand(Reg<Float>),
    Srand(
        /* previous seed */ Reg<Int>,
        /* new seed */ Reg<Int>,
    ),
    ReseedRng(/* previous seed */ Reg<Int>),

    // String processing
    Concat(Reg<Str<'a>>, Reg<Str<'a>>, Reg<Str<'a>>),
    // A chain of three or more concatenations, built in one go (see `Str::concat_n`).
    ConcatN(Reg<Str<'a>>, Vec<Reg<Str<'a>>>),
    StartsWithConst(Reg<Int>, Reg<Str<'a>>, Arc<[u8]>),
    IsMatch(Reg<Int>, Reg<Str<'a>>, Reg<Str<'a>>),
    IsMatchConst(Reg<Int>, Reg<Str<'a>>, Arc<AwkRegex>),
    Match(Reg<Int>, Reg<Str<'a>>, Reg<Str<'a>>),
    MatchConst(Reg<Int>, Reg<Str<'a>>, Arc<AwkRegex>),
    // index(s, t) returns index of substring t in s, 0 if it does not appear.
    SubstrIndex(Reg<Int>, Reg<Str<'a>>, Reg<Str<'a>>),
    SubstrLastIndex(Reg<Int>, Reg<Str<'a>>, Reg<Str<'a>>),
    Strlen(Reg<Int>, Reg<Str<'a>>),
    LenStr(Reg<Int>, Reg<Str<'a>>),
    Sub(
        Reg<Int>,
        /*pat*/ Reg<Str<'a>>,
        /*for*/ Reg<Str<'a>>,
        /*in*/ Reg<Str<'a>>,
    ),
    GSub(
        Reg<Int>,
        /*pat*/ Reg<Str<'a>>,
        /*for*/ Reg<Str<'a>>,
        /*in*/ Reg<Str<'a>>,
    ),
    GenSubDynamic(
        Reg<Str<'a>>,
        /*pat*/ Reg<Str<'a>>,
        /*for*/ Reg<Str<'a>>,
        /*how*/ Reg<Str<'a>>,
        /*in*/ Reg<Str<'a>>,
    ),
    // Sub, GSub and GenSubDynamic with a constant-folded pattern.
    SubConst(
        Reg<Int>,
        /*pat*/ Arc<AwkRegex>,
        /*for*/ Reg<Str<'a>>,
        /*in*/ Reg<Str<'a>>,
    ),
    GSubConst(
        Reg<Int>,
        /*pat*/ Arc<AwkRegex>,
        /*for*/ Reg<Str<'a>>,
        /*in*/ Reg<Str<'a>>,
    ),
    GenSubConst(
        Reg<Str<'a>>,
        /*pat*/ Arc<AwkRegex>,
        /*for*/ Reg<Str<'a>>,
        /*how*/ Reg<Str<'a>>,
        /*in*/ Reg<Str<'a>>,
    ),
    EscapeCSV(Reg<Str<'a>>, Reg<Str<'a>>),
    EscapeTSV(Reg<Str<'a>>, Reg<Str<'a>>),
    Substr(Reg<Str<'a>>, Reg<Str<'a>>, Reg<Int>, Reg<Int>),
    CharAt(Reg<Str<'a>>, Reg<Str<'a>>, Reg<Int>),
    Chars(Reg<runtime::IntMap<Str<'a>>>, Reg<Str<'a>>),
    LastPart(Reg<Str<'a>>, Reg<Str<'a>>, Reg<Str<'a>>),

    // Comparison
    LTFloat(Reg<Int>, Reg<Float>, Reg<Float>),
    LTInt(Reg<Int>, Reg<Int>, Reg<Int>),
    LTStr(Reg<Int>, Reg<Str<'a>>, Reg<Str<'a>>),
    // Comparisons with string operands, following awk's "strnum" rules (see runtime::compare).
    // The kinds start out as Strnum for strings and are refined by the strnum analysis.
    CmpStr {
        op: CmpOp,
        dst: Reg<Int>,
        l: Reg<Str<'a>>,
        r: Reg<Str<'a>>,
        l_kind: StrKind,
        r_kind: StrKind,
    },
    CmpStrNum {
        op: CmpOp,
        dst: Reg<Int>,
        s: Reg<Str<'a>>,
        n: Reg<Float>,
        s_kind: StrKind,
        // Whether `s` is the right operand.
        str_on_right: bool,
    },
    GTFloat(Reg<Int>, Reg<Float>, Reg<Float>),
    GTInt(Reg<Int>, Reg<Int>, Reg<Int>),
    GTStr(Reg<Int>, Reg<Str<'a>>, Reg<Str<'a>>),
    LTEFloat(Reg<Int>, Reg<Float>, Reg<Float>),
    LTEInt(Reg<Int>, Reg<Int>, Reg<Int>),
    LTEStr(Reg<Int>, Reg<Str<'a>>, Reg<Str<'a>>),
    GTEFloat(Reg<Int>, Reg<Float>, Reg<Float>),
    GTEInt(Reg<Int>, Reg<Int>, Reg<Int>),
    GTEStr(Reg<Int>, Reg<Str<'a>>, Reg<Str<'a>>),
    EQFloat(Reg<Int>, Reg<Float>, Reg<Float>),
    EQInt(Reg<Int>, Reg<Int>, Reg<Int>),
    EQStr(Reg<Int>, Reg<Str<'a>>, Reg<Str<'a>>),

    // Columns
    SetColumn(Reg<Int> /* dst column */, Reg<Str<'a>>),
    GetColumn(Reg<Str<'a>>, Reg<Int>),
    JoinCSV(
        Reg<Str<'a>>, /* dst */
        Reg<Int>,     /* start col */
        Reg<Int>,     /* end col */
    ),
    JoinTSV(
        Reg<Str<'a>>, /* dst */
        Reg<Int>,     /* start col */
        Reg<Int>,     /* end col */
    ),
    RecordCSV(Reg<Str<'a>>),
    RecordTSV(Reg<Str<'a>>),
    JoinColumns(
        Reg<Str<'a>>, /* dst */
        Reg<Int>,     /* start col */
        Reg<Int>,     /* end col */
        Reg<Str<'a>>, /* sep */
    ),
    ToUpperAscii(Reg<Str<'a>>, Reg<Str<'a>>),
    ToLowerAscii(Reg<Str<'a>>, Reg<Str<'a>>),

    // File reading.
    ReadErr(Reg<Int>, Reg<Str<'a>>, /*is_file=*/ bool),
    NextLine(Reg<Str<'a>>, Reg<Str<'a>>, /*is_file=*/ bool),
    ReadErrStdin(Reg<Int>),
    NextLineStdin(Reg<Str<'a>>),
    // Fetches line directly into $0.
    NextLineStdinFused(),
    // Advances early to the next file in our sequence
    NextFile(),
    Uuid(Reg<Str<'a>>, Reg<Str<'a>>),
    SnowFlake(Reg<Int>, Reg<Int>),
    Ulid(Reg<Str<'a>>),
    Tsid(Reg<Str<'a>>),
    LocalIp(Reg<Str<'a>>),
    Whoami(Reg<Str<'a>>),
    Version(Reg<Str<'a>>),
    Os(Reg<Str<'a>>),
    OsFamily(Reg<Str<'a>>),
    Arch(Reg<Str<'a>>),
    Pwd(Reg<Str<'a>>),
    UserHome(Reg<Str<'a>>),
    GetEnv(Reg<Str<'a>>, Reg<Str<'a>>, Reg<Str<'a>>),
    // strftime(format, timestamp, flags, timezone), see `date_time::awk_strftime`.
    Strftime(Reg<Str<'a>>, Reg<Str<'a>>, Reg<Int>, Reg<Int>, Reg<Str<'a>>),
    Encode(Reg<Str<'a>>, Reg<Str<'a>>, Reg<Str<'a>>),
    Decode(Reg<Str<'a>>, Reg<Str<'a>>, Reg<Str<'a>>),
    Digest(Reg<Str<'a>>, Reg<Str<'a>>, Reg<Str<'a>>),
    Hmac(Reg<Str<'a>>, Reg<Str<'a>>, Reg<Str<'a>>, Reg<Str<'a>>),
    Jwt(
        Reg<Str<'a>>,
        Reg<Str<'a>>,
        Reg<Str<'a>>,
        Reg<runtime::StrMap<'a, Str<'a>>>,
    ),
    Dejwt(
        Reg<runtime::StrMap<'a, Str<'a>>>,
        Reg<Str<'a>>,
        Reg<Str<'a>>,
    ),
    Encrypt(Reg<Str<'a>>, Reg<Str<'a>>, Reg<Str<'a>>, Reg<Str<'a>>),
    Decrypt(Reg<Str<'a>>, Reg<Str<'a>>, Reg<Str<'a>>, Reg<Str<'a>>),
    Mktime(Reg<Int>, Reg<Str<'a>>, Reg<Int>, Reg<Int>),
    Duration(Reg<Int>, Reg<Str<'a>>),
    Strptime(Reg<Int>, Reg<Str<'a>>, Reg<Str<'a>>, Reg<Str<'a>>),
    UuidExtractTimestamp(Reg<Int>, Reg<Str<'a>>, Reg<Int>),
    DateAdd(Reg<Int>, Reg<Int>, Reg<Int>, Reg<Str<'a>>),
    DateAddStr(Reg<Int>, Reg<Str<'a>>, Reg<Int>, Reg<Str<'a>>),
    DateDiff(Reg<Int>, Reg<Str<'a>>, Reg<Int>, Reg<Int>),
    DateDiffStr(Reg<Int>, Reg<Str<'a>>, Reg<Str<'a>>, Reg<Str<'a>>),
    DateTrunc(Reg<Int>, Reg<Str<'a>>, Reg<Int>),
    DateTruncStr(Reg<Int>, Reg<Str<'a>>, Reg<Str<'a>>),
    ToIso8601(Reg<Str<'a>>, Reg<Int>),
    ToIso8601Str(Reg<Str<'a>>, Reg<Str<'a>>),
    MkBool(Reg<Int>, Reg<Str<'a>>),
    MkPassword(Reg<Str<'a>>, Reg<Int>),
    Systime(Reg<Int>),
    SystimeMs(Reg<Int>),
    // dst = op(a, b, c), see runtime::text_funcs.
    Text(
        TextOp,
        Reg<Str<'a>>,
        Reg<Str<'a>>,
        Reg<Str<'a>>,
        Reg<Str<'a>>,
    ),
    Ord(Reg<Int>, Reg<Str<'a>>),
    // bar(x, min, max, width)
    Bar(Reg<Str<'a>>, Reg<Float>, Reg<Float>, Reg<Float>, Reg<Float>),
    Fend(Reg<Str<'a>>, Reg<Str<'a>>),
    // dst = op(a, b, c, d), see runtime::decimal.
    Decimal(
        DecOp,
        Reg<Str<'a>>,
        Reg<Str<'a>>,
        Reg<Str<'a>>,
        Reg<Str<'a>>,
        Reg<Str<'a>>,
    ),
    DecCmp(Reg<Int>, Reg<Str<'a>>, Reg<Str<'a>>),
    MapStrIntEval(Reg<Float>, Reg<Str<'a>>, Reg<runtime::StrMap<'a, Int>>),
    MapStrFloatEval(Reg<Float>, Reg<Str<'a>>, Reg<runtime::StrMap<'a, Float>>),
    MapStrStrEval(Reg<Float>, Reg<Str<'a>>, Reg<runtime::StrMap<'a, Str<'a>>>),
    Eval(Reg<Float>, Reg<Str<'a>>),
    // min(a, b, ...) and max(a, b, ...): the smallest/largest of 2 or more items.
    Min(Reg<Str<'a>>, Vec<Reg<Str<'a>>>),
    Max(Reg<Str<'a>>, Vec<Reg<Str<'a>>>),
    // The same of numbers (all integers, or numbers), compared as numbers; the flag is `max`
    // (see `math_util::pick_float`).
    MinMaxInt(Reg<Int>, Vec<Reg<Int>>, bool),
    MinMaxFloat(Reg<Float>, Vec<Reg<Float>>, bool),
    // bucket(x, e1, e2, ...): the 1-based index of the interval [e(i), e(i+1)) holding x, else 0.
    Bucket(Reg<Int>, Reg<Float>, Vec<Reg<Float>>),
    // row_hash(c1, c2, ...): a stable xxh64 hash of the columns (see `crypto::row_hash`).
    RowHash(Reg<Int>, Vec<Reg<Str<'a>>>),
    // dst = op(args...), a DataFrame function (see runtime::df) with a string or integer result.
    DfStr(DfOp, Reg<Str<'a>>, Vec<Reg<Str<'a>>>),
    DfInt(DfOp, Reg<Int>, Vec<Reg<Str<'a>>>),
    // n = df_columns(d, arr)
    DfColumns(Reg<Int>, Reg<Str<'a>>, Reg<runtime::IntMap<Str<'a>>>),
    // n = df_col(d, col, arr)
    DfCol(
        Reg<Int>,
        Reg<Str<'a>>,
        Reg<Str<'a>>,
        Reg<runtime::IntMap<Str<'a>>>,
    ),
    // n = df_row(d, i, arr)
    DfRow(
        Reg<Int>,
        Reg<Str<'a>>,
        Reg<Str<'a>>,
        Reg<runtime::StrMap<'a, Str<'a>>>,
    ),
    // n = df_to_map(d, key, val, arr)
    DfToMap(
        Reg<Int>,
        Reg<Str<'a>>,
        Reg<Str<'a>>,
        Reg<Str<'a>>,
        Reg<runtime::StrMap<'a, Str<'a>>>,
    ),
    // d = df_from_array(arr, names)
    DfFromArray(
        Reg<Str<'a>>,
        Reg<runtime::StrMap<'a, Str<'a>>>,
        Reg<Str<'a>>,
    ),
    Seq(
        Reg<runtime::IntMap<Float>>,
        Reg<Float>,
        Reg<Float>,
        Reg<Float>,
    ),
    Url(Reg<runtime::StrMap<'a, Str<'a>>>, Reg<Str<'a>>),
    Pairs(
        Reg<runtime::StrMap<'a, Str<'a>>>,
        Reg<Str<'a>>,
        Reg<Str<'a>>,
        Reg<Str<'a>>,
    ),
    Record(Reg<runtime::StrMap<'a, Str<'a>>>, Reg<Str<'a>>),
    Message(Reg<runtime::StrMap<'a, Str<'a>>>, Reg<Str<'a>>),
    SemVer(Reg<runtime::StrMap<'a, Str<'a>>>, Reg<Str<'a>>),
    Path(Reg<runtime::StrMap<'a, Str<'a>>>, Reg<Str<'a>>),
    DataUrl(Reg<runtime::StrMap<'a, Str<'a>>>, Reg<Str<'a>>),
    DateTime(Reg<runtime::StrMap<'a, Int>>, Reg<Str<'a>>),
    Shlex(Reg<runtime::IntMap<Str<'a>>>, Reg<Str<'a>>),
    Tuple(Reg<runtime::IntMap<Str<'a>>>, Reg<Str<'a>>),
    Flags(Reg<runtime::StrMap<'a, Int>>, Reg<Str<'a>>),
    ParseArray(Reg<runtime::IntMap<Str<'a>>>, Reg<Str<'a>>),
    Hex2Rgb(Reg<runtime::IntMap<Int>>, Reg<Str<'a>>),
    Rgb2Hex(Reg<Str<'a>>, Reg<Int>, Reg<Int>, Reg<Int>),
    Variant(Reg<runtime::StrMap<'a, Str<'a>>>, Reg<Str<'a>>),
    Func(Reg<runtime::IntMap<Str<'a>>>, Reg<Str<'a>>),
    Uniq(
        Reg<runtime::IntMap<Str<'a>>>,
        Reg<runtime::IntMap<Str<'a>>>,
        Reg<Str<'a>>,
    ),
    UniqInt(
        Reg<runtime::IntMap<Int>>,
        Reg<runtime::IntMap<Int>>,
        Reg<Str<'a>>,
    ),
    UniqFloat(
        Reg<runtime::IntMap<Float>>,
        Reg<runtime::IntMap<Float>>,
        Reg<Str<'a>>,
    ),
    TypeOfArray(Reg<Str<'a>>),
    TypeOfNumber(Reg<Str<'a>>),
    // typeof() of a string: "strnum" if it may be a strnum (see strnum_analysis) and looks
    // numeric, "string" otherwise.
    TypeOfString(Reg<Str<'a>>, Reg<Str<'a>>, bool),
    TypeOfUnassigned(Reg<Str<'a>>),
    IsArrayTrue(Reg<Int>),
    IsArrayFalse(Reg<Int>),
    IsIntTrue(Reg<Int>),
    IsIntFalse(Reg<Int>),
    IsStrInt(Reg<Int>, Reg<Str<'a>>),
    IsNumTrue(Reg<Int>),
    IsNumFalse(Reg<Int>),
    IsStrNum(Reg<Int>, Reg<Str<'a>>),
    IsFormat(Reg<Int>, Reg<Str<'a>>, Reg<Str<'a>>),
    IsNull(Reg<Int>, Reg<Str<'a>>),
    HttpGet(
        Reg<runtime::StrMap<'a, Str<'a>>>,
        Reg<Str<'a>>,
        Reg<runtime::StrMap<'a, Str<'a>>>,
    ),
    HttpPost(
        Reg<runtime::StrMap<'a, Str<'a>>>,
        Reg<Str<'a>>,
        Reg<Str<'a>>,
        Reg<runtime::StrMap<'a, Str<'a>>>,
    ),
    SendMail(
        Reg<Str<'a>>,
        Reg<Str<'a>>,
        Reg<Str<'a>>,
        Reg<Str<'a>>,
        Reg<Str<'a>>,
    ),
    S3Get(Reg<Str<'a>>, Reg<Str<'a>>, Reg<Str<'a>>),
    S3Put(Reg<Str<'a>>, Reg<Str<'a>>, Reg<Str<'a>>, Reg<Str<'a>>),
    KvGet(Reg<Str<'a>>, Reg<Str<'a>>, Reg<Str<'a>>),
    KvPut(Reg<Str<'a>>, Reg<Str<'a>>, Reg<Str<'a>>),
    KvDelete(Reg<Str<'a>>, Reg<Str<'a>>),
    KvClear(Reg<Str<'a>>),
    ReadAll(Reg<Str<'a>>, Reg<Str<'a>>),
    WriteAll(Reg<Str<'a>>, Reg<Str<'a>>),
    ReadConfig(Reg<runtime::StrMap<'a, Str<'a>>>, Reg<Str<'a>>),
    LogDebug(Reg<Str<'a>>),
    LogInfo(Reg<Str<'a>>),
    LogWarn(Reg<Str<'a>>),
    LogError(Reg<Str<'a>>),
    SqliteQuery(
        Reg<runtime::IntMap<Str<'a>>>,
        Reg<Str<'a>>,
        Reg<Str<'a>>,
        Reg<runtime::IntMap<Str<'a>>>,
    ),
    SqliteExecute(
        Reg<Int>,
        Reg<Str<'a>>,
        Reg<Str<'a>>,
        Reg<runtime::IntMap<Str<'a>>>,
    ),
    MysqlQuery(
        Reg<runtime::IntMap<Str<'a>>>,
        Reg<Str<'a>>,
        Reg<Str<'a>>,
        Reg<runtime::IntMap<Str<'a>>>,
    ),
    MysqlExecute(
        Reg<Int>,
        Reg<Str<'a>>,
        Reg<Str<'a>>,
        Reg<runtime::IntMap<Str<'a>>>,
    ),
    PgQuery(
        Reg<runtime::IntMap<Str<'a>>>,
        Reg<Str<'a>>,
        Reg<Str<'a>>,
        Reg<runtime::IntMap<Str<'a>>>,
    ),
    PgExecute(
        Reg<Int>,
        Reg<Str<'a>>,
        Reg<Str<'a>>,
        Reg<runtime::IntMap<Str<'a>>>,
    ),
    Publish(Reg<Str<'a>>, Reg<Str<'a>>),
    BloomFilterInsert(Reg<Str<'a>>, Reg<Str<'a>>),
    BloomFilterContains(Reg<Int>, Reg<Str<'a>>, Reg<Str<'a>>),
    BloomFilterContainsWithInsert(Reg<Int>, Reg<Str<'a>>, Reg<Str<'a>>),
    Fake(Reg<Str<'a>>, Reg<Str<'a>>, Reg<Str<'a>>),
    Jev(Reg<Int>, Reg<Str<'a>>, Reg<Str<'a>>, Reg<Float>),
    JevProb(Reg<Float>, Reg<Str<'a>>, Reg<Str<'a>>),
    JevChoice(Reg<Str<'a>>, Reg<Str<'a>>, Reg<Str<'a>>, Reg<Str<'a>>),
    JevScore(Reg<Float>, Reg<Str<'a>>, Reg<Str<'a>>, Reg<Str<'a>>),
    FromJson(Reg<runtime::StrMap<'a, Str<'a>>>, Reg<Str<'a>>),
    JsonFlatten(Reg<runtime::StrMap<'a, Str<'a>>>, Reg<Str<'a>>),
    // A copy of an array of numbers with the numbers as exact text (`numfmt::exact_str_map`), for
    // the builtins that read an array of strings as data.
    MapIntIntToStrs(Reg<runtime::IntMap<Str<'a>>>, Reg<runtime::IntMap<Int>>),
    MapIntFloatToStrs(Reg<runtime::IntMap<Str<'a>>>, Reg<runtime::IntMap<Float>>),
    MapStrIntToStrs(Reg<runtime::StrMap<'a, Str<'a>>>, Reg<runtime::StrMap<'a, Int>>),
    MapStrFloatToStrs(Reg<runtime::StrMap<'a, Str<'a>>>, Reg<runtime::StrMap<'a, Float>>),
    MapIntIntToJson(Reg<Str<'a>>, Reg<runtime::IntMap<Int>>),
    MapIntFloatToJson(Reg<Str<'a>>, Reg<runtime::IntMap<Float>>),
    MapIntStrToJson(Reg<Str<'a>>, Reg<runtime::IntMap<Str<'a>>>),
    MapStrIntToJson(Reg<Str<'a>>, Reg<runtime::StrMap<'a, Int>>),
    MapStrFloatToJson(Reg<Str<'a>>, Reg<runtime::StrMap<'a, Float>>),
    MapStrStrToJson(Reg<Str<'a>>, Reg<runtime::StrMap<'a, Str<'a>>>),
    StrToJson(Reg<Str<'a>>, Reg<Str<'a>>),
    IntToJson(Reg<Str<'a>>, Reg<Int>),
    FloatToJson(Reg<Str<'a>>, Reg<Float>),
    NullToJson(Reg<Str<'a>>),
    JsonValue(Reg<Str<'a>>, Reg<Str<'a>>, Reg<Str<'a>>),
    JsonQuery(Reg<runtime::IntMap<Str<'a>>>, Reg<Str<'a>>, Reg<Str<'a>>),
    JsonHas(Reg<Int>, Reg<Str<'a>>, Reg<Str<'a>>),
    JsonGet(Reg<Str<'a>>, Reg<Str<'a>>, Reg<Str<'a>>),
    JsonSet(Reg<Str<'a>>, Reg<Str<'a>>, Reg<Str<'a>>, Reg<Str<'a>>),
    JsonDel(Reg<Str<'a>>, Reg<Str<'a>>, Reg<Str<'a>>),
    HtmlValue(Reg<Str<'a>>, Reg<Str<'a>>, Reg<Str<'a>>),
    HtmlQuery(Reg<runtime::IntMap<Str<'a>>>, Reg<Str<'a>>, Reg<Str<'a>>),
    XmlValue(Reg<Str<'a>>, Reg<Str<'a>>, Reg<Str<'a>>),
    XmlQuery(Reg<runtime::IntMap<Str<'a>>>, Reg<Str<'a>>, Reg<Str<'a>>),
    DumpMapIntInt(Reg<runtime::IntMap<Int>>),
    DumpMapIntFloat(Reg<runtime::IntMap<Float>>),
    DumpMapIntStr(Reg<runtime::IntMap<Str<'a>>>),
    DumpMapStrInt(Reg<runtime::StrMap<'a, Int>>),
    DumpMapStrFloat(Reg<runtime::StrMap<'a, Float>>),
    DumpMapStrStr(Reg<runtime::StrMap<'a, Str<'a>>>),
    DumpStr(Reg<Str<'a>>),
    DumpInt(Reg<Int>),
    DumpFloat(Reg<Float>),
    DumpNull(),
    MapIntIntJoin(Reg<Str<'a>>, Reg<runtime::IntMap<Int>>, Reg<Str<'a>>),
    MapIntFloatJoin(Reg<Str<'a>>, Reg<runtime::IntMap<Float>>, Reg<Str<'a>>),
    MapIntStrJoin(Reg<Str<'a>>, Reg<runtime::IntMap<Str<'a>>>, Reg<Str<'a>>),
    MapIntIntMax(Reg<Int>, Reg<runtime::IntMap<Int>>),
    MapIntFloatMax(Reg<Float>, Reg<runtime::IntMap<Float>>),
    MapIntIntMin(Reg<Int>, Reg<runtime::IntMap<Int>>),
    MapIntFloatMin(Reg<Float>, Reg<runtime::IntMap<Float>>),
    MapIntIntSum(Reg<Int>, Reg<runtime::IntMap<Int>>),
    MapIntFloatSum(Reg<Float>, Reg<runtime::IntMap<Float>>),
    MapIntFloatMean(Reg<Float>, Reg<runtime::IntMap<Float>>),
    FromCsv(Reg<runtime::IntMap<Str<'a>>>, Reg<Str<'a>>),
    MapIntIntToCsv(Reg<Str<'a>>, Reg<runtime::IntMap<Int>>),
    MapIntFloatToCsv(Reg<Str<'a>>, Reg<runtime::IntMap<Float>>),
    MapIntStrToCsv(Reg<Str<'a>>, Reg<runtime::IntMap<Str<'a>>>),
    Trim(Reg<Str<'a>>, Reg<Str<'a>>, Reg<Str<'a>>),
    Escape(Reg<Str<'a>>, Reg<Str<'a>>, Reg<Str<'a>>),
    Color(Reg<Str<'a>>, Reg<Str<'a>>, Reg<Str<'a>>),
    Truncate(Reg<Str<'a>>, Reg<Str<'a>>, Reg<Int>, Reg<Str<'a>>),
    Parse(
        Reg<runtime::StrMap<'a, Str<'a>>>,
        Reg<Str<'a>>,
        Reg<Str<'a>>,
    ),
    RegexParse(Reg<runtime::IntMap<Str<'a>>>, Reg<Str<'a>>, Reg<Str<'a>>),
    Grok(
        Reg<runtime::StrMap<'a, Str<'a>>>,
        Reg<Str<'a>>,
        Reg<Str<'a>>,
        Reg<Str<'a>>,
    ),
    Strtonum(Reg<Float>, Reg<Str<'a>>),
    // gawk's strtonum(); the flag is whether the argument may be a strnum (see
    // `math_util::awk_strtonum`).
    AwkStrtonum(Reg<Float>, Reg<Str<'a>>, bool),
    FormatBytes(Reg<Str<'a>>, Reg<Float>),
    ToBytes(Reg<Int>, Reg<Str<'a>>),
    StartsWith(Reg<Int>, Reg<Str<'a>>, Reg<Str<'a>>),
    EndsWith(Reg<Int>, Reg<Str<'a>>, Reg<Str<'a>>),
    TextContains(Reg<Int>, Reg<Str<'a>>, Reg<Str<'a>>),
    EqIgnoreCase(Reg<Int>, Reg<Str<'a>>, Reg<Str<'a>>),
    Capitalize(Reg<Str<'a>>, Reg<Str<'a>>),
    UnCapitalize(Reg<Str<'a>>, Reg<Str<'a>>),
    CamelCase(Reg<Str<'a>>, Reg<Str<'a>>),
    KebabCase(Reg<Str<'a>>, Reg<Str<'a>>),
    SnakeCase(Reg<Str<'a>>, Reg<Str<'a>>),
    TitleCase(Reg<Str<'a>>, Reg<Str<'a>>),
    PascalCase(Reg<Str<'a>>, Reg<Str<'a>>),
    Figlet(Reg<Str<'a>>, Reg<Str<'a>>),
    PadLeft(Reg<Str<'a>>, Reg<Str<'a>>, Reg<Int>, Reg<Str<'a>>),
    PadRight(Reg<Str<'a>>, Reg<Str<'a>>, Reg<Int>, Reg<Str<'a>>),
    PadBoth(Reg<Str<'a>>, Reg<Str<'a>>, Reg<Int>, Reg<Str<'a>>),
    StrCmp(Reg<Int>, Reg<Str<'a>>, Reg<Str<'a>>),
    Similar(Reg<Float>, Reg<Str<'a>>, Reg<Str<'a>>),
    Mask(Reg<Str<'a>>, Reg<Str<'a>>),
    Repeat(Reg<Str<'a>>, Reg<Str<'a>>, Reg<Int>),
    Wrap(Reg<Str<'a>>, Reg<Str<'a>>, Reg<Int>),
    DefaultIfEmpty(Reg<Str<'a>>, Reg<Str<'a>>, Reg<Str<'a>>),
    AppendIfMissing(Reg<Str<'a>>, Reg<Str<'a>>, Reg<Str<'a>>),
    PrependIfMissing(Reg<Str<'a>>, Reg<Str<'a>>, Reg<Str<'a>>),
    RemoveIfEnd(Reg<Str<'a>>, Reg<Str<'a>>, Reg<Str<'a>>),
    RemoveIfBegin(Reg<Str<'a>>, Reg<Str<'a>>, Reg<Str<'a>>),
    Quote(Reg<Str<'a>>, Reg<Str<'a>>),
    DoubleQuote(Reg<Str<'a>>, Reg<Str<'a>>),
    Words(Reg<runtime::IntMap<Str<'a>>>, Reg<Str<'a>>),
    Lines(Reg<runtime::IntMap<Str<'a>>>, Reg<Str<'a>>),
    UpdateUsedFields(),
    // Set the corresponding index in the FI variable. This is equivalent of loading FI, but we
    // keep this as a separate instruction to make static analysis easier.
    SetFI(Reg<Int>, Reg<Int>),

    // Split
    SplitInt(
        Reg<Int>,
        Reg<Str<'a>>,
        Reg<runtime::IntMap<Str<'a>>>,
        Reg<Str<'a>>,
    ),
    SplitStr(
        Reg<Int>,
        Reg<Str<'a>>,
        Reg<runtime::StrMap<'a, Str<'a>>>,
        Reg<Str<'a>>,
    ),
    // SplitInt and SplitStr with a constant-folded regex (never one of the separators that
    // split() treats specially, see `RegexCache::split_internal`).
    SplitIntConst(
        Reg<Int>,
        Reg<Str<'a>>,
        Reg<runtime::IntMap<Str<'a>>>,
        Arc<AwkRegex>,
    ),
    SplitStrConst(
        Reg<Int>,
        Reg<Str<'a>>,
        Reg<runtime::StrMap<'a, Str<'a>>>,
        Arc<AwkRegex>,
    ),
    // split(s, arr, pat, seps), or patsplit(s, arr, re, seps) when `patsplit` is set: `arr` and
    // `seps` are maps from ints or strings to strings.
    SplitSeps {
        res: Reg<Int>,
        to_split: Reg<Str<'a>>,
        arr_ty: Ty,
        arr: NumTy,
        pat: Reg<Str<'a>>,
        seps_ty: Ty,
        seps: NumTy,
        patsplit: bool,
        // The constant-folded regex for `pat`, if any. `pat` still holds the pattern text.
        re: Option<Arc<AwkRegex>>,
    },
    // match(s, re, arr, SUBSEP)
    MatchArrStr(
        Reg<Int>,
        Reg<Str<'a>>,
        Reg<Str<'a>>,
        Reg<runtime::StrMap<'a, Str<'a>>>,
        Reg<Str<'a>>,
    ),
    // `strnum[i]` is set when the string argument `args[i]` may be a strnum (see
    // strnum_analysis), so that e.g. `%c` formats it as a number when it looks like one.
    Sprintf {
        dst: Reg<Str<'a>>,
        fmt: Reg<Str<'a>>,
        args: Vec<(NumTy, Ty)>,
        strnum: Vec<bool>,
    },
    Printf {
        output: Option<(Reg<Str<'a>>, FileSpec)>,
        fmt: Reg<Str<'a>>,
        args: Vec<(NumTy, Ty)>,
        strnum: Vec<bool>,
    },
    PrintAll {
        output: Option<(Reg<Str<'a>>, FileSpec)>,
        args: Vec<Reg<Str<'a>>>,
    },
    // close(file): stores the exit status of a command, 0 for a file, -1 if it was not open.
    Close(Reg<Int>, Reg<Str<'a>>),
    // fflush(name): 0 on success, -1 if `name` is not open for output; "" flushes all output.
    Fflush(Reg<Int>, Reg<Str<'a>>),
    RunCmd(Reg<Int>, Reg<Str<'a>>),
    RunCmd2(Reg<runtime::StrMap<'a, Str<'a>>>, Reg<Str<'a>>),
    Exit(Reg<Int>),
    // See `builtins::Function::SetExit`: (code, keep the earlier code).
    SetExit(Reg<Int>, Reg<Int>),
    Exiting(Reg<Int>),
    TryScope(
        /* 1 if `E` succeeded (on leaving) */ Reg<Int>,
        /* 1: enter, 0: leave */ Reg<Int>,
    ),

    // Map operations
    Lookup {
        map_ty: Ty,
        dst: NumTy,
        map: NumTy,
        key: NumTy,
    },
    Contains {
        map_ty: Ty,
        dst: NumTy,
        map: NumTy,
        key: NumTy,
    },
    Delete {
        map_ty: Ty,
        map: NumTy,
        key: NumTy,
    },
    Clear {
        map_ty: Ty,
        map: NumTy,
    },
    // asort(src, dst, how): the two maps have the same value type, but their key types may differ.
    // The flag is whether the string values of `src` may be strnums (see strnum_analysis): if not,
    // they sort as strings even when they look numeric. An empty `how` is the default order.
    Asort {
        res: Reg<Int>,
        src_ty: Ty,
        src: NumTy,
        dst_ty: Ty,
        dst: NumTy,
        strnum: bool,
        how: Reg<Str<'a>>,
    },
    // asorti(src, dst, how): `dst` maps ints or strings to strings, `src` is any map.
    Asorti {
        res: Reg<Int>,
        src_ty: Ty,
        src: NumTy,
        dst_ty: Ty,
        dst: NumTy,
        how: Reg<Str<'a>>,
    },
    // _median/_quantile/_var/_stddev/_mode(map): see runtime::array_stats::array_stat.
    ArrayStat {
        res: Reg<Float>,
        map_ty: Ty,
        map: NumTy,
        kind: Reg<Int>,
        q: Reg<Float>,
    },
    ArrayCountDistinct {
        res: Reg<Int>,
        map_ty: Ty,
        map: NumTy,
    },
    // _argmax(map) (dir 1) and _argmin(map) (dir -1): see runtime::array_stats::arg_ext.
    ArrayArg {
        res: Reg<Str<'a>>,
        map_ty: Ty,
        map: NumTy,
        dir: Reg<Int>,
    },
    ArrayTop {
        res: Reg<runtime::IntMap<Str<'a>>>,
        map_ty: Ty,
        map: NumTy,
        k: Reg<Int>,
    },
    Len {
        map_ty: Ty,
        dst: NumTy,
        map: NumTy,
    },
    Store {
        map_ty: Ty,
        map: NumTy,
        key: NumTy,
        val: NumTy,
    },
    IncInt {
        map_ty: Ty,
        map: NumTy,
        key: NumTy,
        dst: NumTy,
        by: Reg<Int>,
    },
    IncFloat {
        map_ty: Ty,
        map: NumTy,
        key: NumTy,
        dst: NumTy,
        by: Reg<Float>,
    },
    IterBegin {
        map_ty: Ty,
        dst: NumTy,
        map: NumTy,
    },
    IterHasNext {
        iter_ty: Ty,
        dst: NumTy,
        iter: NumTy,
    },
    IterGetNext {
        iter_ty: Ty,
        dst: NumTy,
        iter: NumTy,
    },
    // Special variables
    LoadVarStr(Reg<Str<'a>>, Variable),
    StoreVarStr(Variable, Reg<Str<'a>>),
    LoadVarInt(Reg<Int>, Variable),
    StoreVarInt(Variable, Reg<Int>),
    LoadVarIntMap(Reg<runtime::IntMap<Str<'a>>>, Variable),
    StoreVarIntMap(Variable, Reg<runtime::IntMap<Str<'a>>>),
    LoadVarStrMap(Reg<runtime::StrMap<'a, Int>>, Variable),
    LoadVarStrStrMap(Reg<runtime::StrMap<'a, Str<'a>>>, Variable),
    StoreVarStrMap(Variable, Reg<runtime::StrMap<'a, Int>>),
    #[allow(dead_code)]
    StoreVarStrStrMap(Variable, Reg<runtime::StrMap<'a, Str<'a>>>),

    LoadSlot {
        ty: Ty,
        slot: Int,
        dst: NumTy,
    },
    StoreSlot {
        ty: Ty,
        slot: Int,
        src: NumTy,
    },

    // Control
    JmpIf(Reg<Int>, Label),
    Jmp(Label),

    // Functions
    // TODO: we may need to push iterators as well?
    Push(Ty, NumTy),
    Pop(Ty, NumTy),
    Call(usize),
    Ret,
}

impl<T> Reg<T> {
    pub(crate) fn index(&self) -> usize {
        self.0 as usize
    }
}

// For accumulating register-specific metadata
pub(crate) trait Accum {
    fn reflect(&self) -> (NumTy, compile::Ty);
    fn accum(&self, mut f: impl FnMut(NumTy, compile::Ty)) {
        let (reg, ty) = self.reflect();
        f(reg, ty)
    }
}

pub(crate) trait Get<T> {
    fn get(&self, r: Reg<T>) -> &T;
    fn get_mut(&mut self, r: Reg<T>) -> &mut T;
}

fn _dbg_check_index<T>(desc: &str, Storage { regs, .. }: &Storage<T>, r: usize) {
    assert!(
        r < regs.len(),
        "[{}] index {} is out of bounds (len={})",
        desc,
        r,
        regs.len()
    );
}

macro_rules! impl_accum  {
    ($t:ty, $ty:tt, $($lt:tt),+) => {
        impl<$($lt),*> Accum for Reg<$t> {
            fn reflect(&self) -> (NumTy, compile::Ty) {
                (self.index() as NumTy, compile::Ty::$ty)
            }
        }
    };
    ($t:ty, $ty:tt,) => {
        impl Accum for Reg<$t> {
            fn reflect(&self) -> (NumTy, compile::Ty) {
                (self.index() as NumTy, compile::Ty::$ty)
            }
        }
    };
}

macro_rules! impl_get {
    ($t:ty, $fld:ident, $ty:tt $(,$lt:tt)*) => {
        impl_accum!($t, $ty, $($lt),*);
        impl<'a, LR: runtime::LineReader> Get<$t> for Interp<'a, LR> {
            #[inline(always)]
            fn get(&self, r: Reg<$t>) -> &$t {
                #[cfg(debug_assertions)]
                _dbg_check_index(
                    concat!(stringify!($t), "_", stringify!($fld)),
                    &self.$fld,
                    r.index(),
                );
                index(&self.$fld, &r)
            }
            #[inline(always)]
            fn get_mut(&mut self, r: Reg<$t>) -> &mut $t {
                #[cfg(debug_assertions)]
                _dbg_check_index(
                    concat!(stringify!($t), "_", stringify!($fld)),
                    &self.$fld,
                    r.index(),
                );
                index_mut(&mut self.$fld, &r)
            }
        }
    };
}

impl_get!(Int, ints, Int);
impl_get!(Str<'a>, strs, Str, 'a);
impl_get!(Float, floats, Float);
impl_get!(runtime::IntMap<Float>, maps_int_float, MapIntFloat);
impl_get!(runtime::IntMap<Int>, maps_int_int, MapIntInt);
impl_get!(runtime::IntMap<Str<'a>>, maps_int_str, MapIntStr, 'a);
impl_get!(runtime::StrMap<'a, Float>, maps_str_float, MapStrFloat, 'a);
impl_get!(runtime::StrMap<'a, Int>, maps_str_int, MapStrInt, 'a);
impl_get!(runtime::StrMap<'a, Str<'a>>, maps_str_str, MapStrStr, 'a);
impl_get!(runtime::Iter<Int>, iters_int, IterInt);
impl_get!(runtime::Iter<Str<'a>>, iters_str, IterStr, 'a);

// Helpful for avoiding big match statements when computing basic walks of the bytecode.
impl<'a> Instr<'a> {
    pub(crate) fn accum(&self, mut f: impl FnMut(NumTy, compile::Ty)) {
        use Instr::*;
        match self {
            StoreConstStr(sr, _s) => sr.accum(&mut f),
            StoreConstInt(ir, _i) => ir.accum(&mut f),
            StoreConstFloat(fr, _f) => fr.accum(&mut f),
            IntToStr(sr, ir) => {
                sr.accum(&mut f);
                ir.accum(&mut f)
            }
            FloatToStr(sr, fr) | FloatToStrOfmt(sr, fr) | FloatToStrExact(sr, fr) => {
                sr.accum(&mut f);
                fr.accum(&mut f);
            }
            Uuid(sr, version) => {
                sr.accum(&mut f);
                version.accum(&mut f);
            }
            SnowFlake(sr, machine_id) => {
                sr.accum(&mut f);
                machine_id.accum(&mut f);
            }
            Ulid(sr) => {
                sr.accum(&mut f);
            }
            Tsid(sr) => {
                sr.accum(&mut f);
            }
            Whoami(sr) | Version(sr) | Os(sr) | OsFamily(sr) | Arch(sr) | Pwd(sr)
            | UserHome(sr) => {
                sr.accum(&mut f);
            }
            GetEnv(sr, name, default_value) => {
                sr.accum(&mut f);
                name.accum(&mut f);
                default_value.accum(&mut f);
            }
            LocalIp(sr) => {
                sr.accum(&mut f);
            }
            Systime(sr) | SystimeMs(sr) => {
                sr.accum(&mut f);
            }
            Text(_, dst, a, b, c) => {
                dst.accum(&mut f);
                a.accum(&mut f);
                b.accum(&mut f);
                c.accum(&mut f);
            }
            Ord(dst, s) => {
                dst.accum(&mut f);
                s.accum(&mut f);
            }
            Bar(dst, x, min, max, width) => {
                dst.accum(&mut f);
                x.accum(&mut f);
                min.accum(&mut f);
                max.accum(&mut f);
                width.accum(&mut f);
            }
            Encode(res, format, text) => {
                res.accum(&mut f);
                format.accum(&mut f);
                text.accum(&mut f);
            }
            Decode(res, format, text) => {
                res.accum(&mut f);
                format.accum(&mut f);
                text.accum(&mut f);
            }
            Escape(res, format, text) => {
                res.accum(&mut f);
                format.accum(&mut f);
                text.accum(&mut f);
            }
            Color(res, spec, text) => {
                res.accum(&mut f);
                spec.accum(&mut f);
                text.accum(&mut f);
            }
            Digest(res, algorithm, text) => {
                res.accum(&mut f);
                algorithm.accum(&mut f);
                text.accum(&mut f);
            }
            Hmac(res, algorithm, key, text) => {
                res.accum(&mut f);
                algorithm.accum(&mut f);
                key.accum(&mut f);
                text.accum(&mut f);
            }
            Jwt(res, algorithm, key, payload) => {
                res.accum(&mut f);
                algorithm.accum(&mut f);
                key.accum(&mut f);
                payload.accum(&mut f);
            }
            Dejwt(res, key, token) => {
                res.accum(&mut f);
                key.accum(&mut f);
                token.accum(&mut f);
            }
            Encrypt(res, mode, plain_text, key) => {
                res.accum(&mut f);
                mode.accum(&mut f);
                plain_text.accum(&mut f);
                key.accum(&mut f);
            }
            Decrypt(res, mode, encrypted_text, key) => {
                res.accum(&mut f);
                mode.accum(&mut f);
                encrypted_text.accum(&mut f);
                key.accum(&mut f);
            }
            Strftime(res, format, timestamp, flags, tz) => {
                res.accum(&mut f);
                format.accum(&mut f);
                timestamp.accum(&mut f);
                flags.accum(&mut f);
                tz.accum(&mut f);
            }
            Mktime(res, date_time_text, utc, timezone) => {
                res.accum(&mut f);
                date_time_text.accum(&mut f);
                utc.accum(&mut f);
                timezone.accum(&mut f);
            }
            Duration(res, expr) => {
                res.accum(&mut f);
                expr.accum(&mut f);
            }
            Strptime(res, text, format, timezone) => {
                res.accum(&mut f);
                text.accum(&mut f);
                format.accum(&mut f);
                timezone.accum(&mut f);
            }
            UuidExtractTimestamp(res, id, epoch_ms) => {
                res.accum(&mut f);
                id.accum(&mut f);
                epoch_ms.accum(&mut f);
            }
            DateAdd(res, timestamp, n, unit) => {
                res.accum(&mut f);
                timestamp.accum(&mut f);
                n.accum(&mut f);
                unit.accum(&mut f);
            }
            DateAddStr(res, date_time_text, n, unit) => {
                res.accum(&mut f);
                date_time_text.accum(&mut f);
                n.accum(&mut f);
                unit.accum(&mut f);
            }
            DateDiff(res, unit, start, end) => {
                res.accum(&mut f);
                unit.accum(&mut f);
                start.accum(&mut f);
                end.accum(&mut f);
            }
            DateDiffStr(res, unit, start, end) => {
                res.accum(&mut f);
                unit.accum(&mut f);
                start.accum(&mut f);
                end.accum(&mut f);
            }
            DateTrunc(res, unit, timestamp) => {
                res.accum(&mut f);
                unit.accum(&mut f);
                timestamp.accum(&mut f);
            }
            DateTruncStr(res, unit, date_time_text) => {
                res.accum(&mut f);
                unit.accum(&mut f);
                date_time_text.accum(&mut f);
            }
            ToIso8601(res, timestamp) => {
                res.accum(&mut f);
                timestamp.accum(&mut f);
            }
            ToIso8601Str(res, date_time_text) => {
                res.accum(&mut f);
                date_time_text.accum(&mut f);
            }
            MkBool(res, text) => {
                res.accum(&mut f);
                text.accum(&mut f);
            }
            MkPassword(res, len) => {
                res.accum(&mut f);
                len.accum(&mut f);
            }
            Fend(dst, src) => {
                dst.accum(&mut f);
                src.accum(&mut f);
            }
            Decimal(_, dst, a, b, c, d) => {
                dst.accum(&mut f);
                a.accum(&mut f);
                b.accum(&mut f);
                c.accum(&mut f);
                d.accum(&mut f);
            }
            DecCmp(dst, a, b) => {
                dst.accum(&mut f);
                a.accum(&mut f);
                b.accum(&mut f);
            }
            MapStrIntEval(dst, formula, context) => {
                dst.accum(&mut f);
                formula.accum(&mut f);
                context.accum(&mut f);
            }
            MapStrFloatEval(dst, formula, context) => {
                dst.accum(&mut f);
                formula.accum(&mut f);
                context.accum(&mut f);
            }
            MapStrStrEval(dst, formula, context) => {
                dst.accum(&mut f);
                formula.accum(&mut f);
                context.accum(&mut f);
            }
            Eval(dst, formula) => {
                dst.accum(&mut f);
                formula.accum(&mut f);
            }
            Url(dst, src) => {
                dst.accum(&mut f);
                src.accum(&mut f);
            }
            Pairs(dst, src, pair_sep, kv_sep) => {
                dst.accum(&mut f);
                src.accum(&mut f);
                pair_sep.accum(&mut f);
                kv_sep.accum(&mut f);
            }
            Record(dst, src) => {
                dst.accum(&mut f);
                src.accum(&mut f);
            }
            Message(dst, src) => {
                dst.accum(&mut f);
                src.accum(&mut f);
            }
            SemVer(dst, src) => {
                dst.accum(&mut f);
                src.accum(&mut f);
            }
            Path(dst, src) => {
                dst.accum(&mut f);
                src.accum(&mut f);
            }
            DataUrl(dst, src) => {
                dst.accum(&mut f);
                src.accum(&mut f);
            }
            DateTime(dst, timestamp) => {
                dst.accum(&mut f);
                timestamp.accum(&mut f);
            }
            Shlex(dst, text) => {
                dst.accum(&mut f);
                text.accum(&mut f);
            }
            Tuple(dst, text) => {
                dst.accum(&mut f);
                text.accum(&mut f);
            }
            Flags(dst, text) => {
                dst.accum(&mut f);
                text.accum(&mut f);
            }
            ParseArray(dst, text) => {
                dst.accum(&mut f);
                text.accum(&mut f);
            }
            Hex2Rgb(dst, text) => {
                dst.accum(&mut f);
                text.accum(&mut f);
            }
            Rgb2Hex(dst, red, green, blue) => {
                dst.accum(&mut f);
                red.accum(&mut f);
                green.accum(&mut f);
                blue.accum(&mut f);
            }
            Variant(dst, text) => {
                dst.accum(&mut f);
                text.accum(&mut f);
            }
            Func(dst, text) => {
                dst.accum(&mut f);
                text.accum(&mut f);
            }
            HttpGet(dst, url, headers) => {
                dst.accum(&mut f);
                url.accum(&mut f);
                headers.accum(&mut f);
            }
            HttpPost(dst, url, body, headers) => {
                dst.accum(&mut f);
                url.accum(&mut f);
                headers.accum(&mut f);
                body.accum(&mut f);
            }
            SendMail(from, to, subject, body, url) => {
                from.accum(&mut f);
                to.accum(&mut f);
                subject.accum(&mut f);
                body.accum(&mut f);
                url.accum(&mut f);
            }
            S3Get(dst, bucket, object_name) => {
                dst.accum(&mut f);
                bucket.accum(&mut f);
                object_name.accum(&mut f);
            }
            S3Put(dst, bucket, object_name, body) => {
                dst.accum(&mut f);
                bucket.accum(&mut f);
                object_name.accum(&mut f);
                body.accum(&mut f);
            }
            KvGet(dst, namespace, key) => {
                dst.accum(&mut f);
                namespace.accum(&mut f);
                key.accum(&mut f);
            }
            KvPut(namespace, key, value) => {
                namespace.accum(&mut f);
                key.accum(&mut f);
                value.accum(&mut f);
            }
            KvDelete(namespace, key) => {
                namespace.accum(&mut f);
                key.accum(&mut f);
            }
            KvClear(namespace) => {
                namespace.accum(&mut f);
            }
            ReadAll(dst, path) => {
                dst.accum(&mut f);
                path.accum(&mut f);
            }
            WriteAll(path, content) => {
                path.accum(&mut f);
                content.accum(&mut f);
            }
            ReadConfig(dst, path) => {
                dst.accum(&mut f);
                path.accum(&mut f);
            }
            LogDebug(message) => {
                message.accum(&mut f);
            }
            LogInfo(message) => {
                message.accum(&mut f);
            }
            LogWarn(message) => {
                message.accum(&mut f);
            }
            LogError(message) => {
                message.accum(&mut f);
            }
            SqliteQuery(dst, db_path, sql, params) => {
                dst.accum(&mut f);
                db_path.accum(&mut f);
                sql.accum(&mut f);
                params.accum(&mut f);
            }
            SqliteExecute(dst, db_path, sql, params) => {
                dst.accum(&mut f);
                db_path.accum(&mut f);
                sql.accum(&mut f);
                params.accum(&mut f);
            }
            MysqlQuery(dst, db_url, sql, params) => {
                dst.accum(&mut f);
                db_url.accum(&mut f);
                sql.accum(&mut f);
                params.accum(&mut f);
            }
            MysqlExecute(dst, db_url, sql, params) => {
                dst.accum(&mut f);
                db_url.accum(&mut f);
                sql.accum(&mut f);
                params.accum(&mut f);
            }
            PgQuery(dst, db_url, sql, params) => {
                dst.accum(&mut f);
                db_url.accum(&mut f);
                sql.accum(&mut f);
                params.accum(&mut f);
            }
            PgExecute(dst, db_url, sql, params) => {
                dst.accum(&mut f);
                db_url.accum(&mut f);
                sql.accum(&mut f);
                params.accum(&mut f);
            }
            Publish(namespace, body) => {
                namespace.accum(&mut f);
                body.accum(&mut f);
            }
            BloomFilterInsert(item, group) => {
                item.accum(&mut f);
                group.accum(&mut f);
            }
            BloomFilterContains(dst, item, group) => {
                dst.accum(&mut f);
                item.accum(&mut f);
                group.accum(&mut f);
            }
            BloomFilterContainsWithInsert(dst, item, group) => {
                dst.accum(&mut f);
                item.accum(&mut f);
                group.accum(&mut f);
            }
            Jev(dst, record, instructions, threshold) => {
                dst.accum(&mut f);
                record.accum(&mut f);
                instructions.accum(&mut f);
                threshold.accum(&mut f);
            }
            JevProb(dst, record, instructions) => {
                dst.accum(&mut f);
                record.accum(&mut f);
                instructions.accum(&mut f);
            }
            JevChoice(dst, record, instructions, options) => {
                dst.accum(&mut f);
                record.accum(&mut f);
                instructions.accum(&mut f);
                options.accum(&mut f);
            }
            JevScore(dst, record, instructions, levels) => {
                dst.accum(&mut f);
                record.accum(&mut f);
                instructions.accum(&mut f);
                levels.accum(&mut f);
            }
            Fake(dst, data, locale) => {
                dst.accum(&mut f);
                data.accum(&mut f);
                locale.accum(&mut f);
            }
            FromJson(dst, src) | JsonFlatten(dst, src) => {
                dst.accum(&mut f);
                src.accum(&mut f);
            }
            MapIntIntToStrs(dst, arr) => {
                dst.accum(&mut f);
                arr.accum(&mut f);
            }
            MapIntFloatToStrs(dst, arr) => {
                dst.accum(&mut f);
                arr.accum(&mut f);
            }
            MapStrIntToStrs(dst, arr) => {
                dst.accum(&mut f);
                arr.accum(&mut f);
            }
            MapStrFloatToStrs(dst, arr) => {
                dst.accum(&mut f);
                arr.accum(&mut f);
            }
            MapIntIntToJson(dst, arr) => {
                dst.accum(&mut f);
                arr.accum(&mut f);
            }
            MapIntFloatToJson(dst, arr) => {
                dst.accum(&mut f);
                arr.accum(&mut f);
            }
            MapIntStrToJson(dst, arr) => {
                dst.accum(&mut f);
                arr.accum(&mut f);
            }
            MapStrIntToJson(dst, arr) => {
                dst.accum(&mut f);
                arr.accum(&mut f);
            }
            MapStrFloatToJson(dst, arr) => {
                dst.accum(&mut f);
                arr.accum(&mut f);
            }
            MapStrStrToJson(dst, arr) => {
                dst.accum(&mut f);
                arr.accum(&mut f);
            }
            StrToJson(dst, text) => {
                dst.accum(&mut f);
                text.accum(&mut f);
            }
            IntToJson(dst, num) => {
                dst.accum(&mut f);
                num.accum(&mut f);
            }
            FloatToJson(dst, num) => {
                dst.accum(&mut f);
                num.accum(&mut f);
            }
            NullToJson(dst) => {
                dst.accum(&mut f);
            }
            JsonValue(dst, json_text, json_path) => {
                dst.accum(&mut f);
                json_text.accum(&mut f);
                json_path.accum(&mut f);
            }
            JsonHas(dst, json_text, key) => {
                dst.accum(&mut f);
                json_text.accum(&mut f);
                key.accum(&mut f);
            }
            JsonGet(dst, json_text, key) | JsonDel(dst, json_text, key) => {
                dst.accum(&mut f);
                json_text.accum(&mut f);
                key.accum(&mut f);
            }
            JsonSet(dst, json_text, key, value) => {
                dst.accum(&mut f);
                json_text.accum(&mut f);
                key.accum(&mut f);
                value.accum(&mut f);
            }
            JsonQuery(dst, json_text, json_path) => {
                dst.accum(&mut f);
                json_text.accum(&mut f);
                json_path.accum(&mut f);
            }
            HtmlValue(dst, html_text, selector) => {
                dst.accum(&mut f);
                html_text.accum(&mut f);
                selector.accum(&mut f);
            }
            HtmlQuery(dst, html_text, selector) => {
                dst.accum(&mut f);
                html_text.accum(&mut f);
                selector.accum(&mut f);
            }
            XmlValue(dst, xml_text, xpath) => {
                dst.accum(&mut f);
                xml_text.accum(&mut f);
                xpath.accum(&mut f);
            }
            XmlQuery(dst, xml_text, xpath) => {
                dst.accum(&mut f);
                xml_text.accum(&mut f);
                xpath.accum(&mut f);
            }
            DumpMapIntInt(arr) => {
                arr.accum(&mut f);
            }
            DumpMapIntFloat(arr) => {
                arr.accum(&mut f);
            }
            DumpMapIntStr(arr) => {
                arr.accum(&mut f);
            }
            DumpMapStrInt(arr) => {
                arr.accum(&mut f);
            }
            DumpMapStrFloat(arr) => {
                arr.accum(&mut f);
            }
            DumpMapStrStr(arr) => {
                arr.accum(&mut f);
            }
            DumpStr(text) => {
                text.accum(&mut f);
            }
            DumpInt(num) => {
                num.accum(&mut f);
            }
            DumpFloat(num) => {
                num.accum(&mut f);
            }
            DumpNull() => {}
            MapIntIntJoin(dst, arr, target) => {
                dst.accum(&mut f);
                arr.accum(&mut f);
                target.accum(&mut f);
            }
            MapIntFloatJoin(dst, arr, sep) => {
                dst.accum(&mut f);
                arr.accum(&mut f);
                sep.accum(&mut f);
            }
            MapIntStrJoin(dst, arr, sep) => {
                dst.accum(&mut f);
                arr.accum(&mut f);
                sep.accum(&mut f);
            }
            MapIntIntMax(dst, arr) => {
                dst.accum(&mut f);
                arr.accum(&mut f);
            }
            MapIntFloatMax(dst, arr) => {
                dst.accum(&mut f);
                arr.accum(&mut f);
            }
            MapIntIntMin(dst, arr) => {
                dst.accum(&mut f);
                arr.accum(&mut f);
            }
            MapIntFloatMin(dst, arr) => {
                dst.accum(&mut f);
                arr.accum(&mut f);
            }
            MapIntIntSum(dst, arr) => {
                dst.accum(&mut f);
                arr.accum(&mut f);
            }
            MapIntFloatSum(dst, arr) => {
                dst.accum(&mut f);
                arr.accum(&mut f);
            }
            MapIntFloatMean(dst, arr) => {
                dst.accum(&mut f);
                arr.accum(&mut f);
            }
            FromCsv(dst, src) => {
                dst.accum(&mut f);
                src.accum(&mut f);
            }
            MapIntIntToCsv(dst, arr) => {
                dst.accum(&mut f);
                arr.accum(&mut f);
            }
            MapIntFloatToCsv(dst, arr) => {
                dst.accum(&mut f);
                arr.accum(&mut f);
            }
            MapIntStrToCsv(dst, arr) => {
                dst.accum(&mut f);
                arr.accum(&mut f);
            }
            Max(dst, args) | Min(dst, args) | DfStr(_, dst, args) => {
                dst.accum(&mut f);
                for a in args {
                    a.accum(&mut f);
                }
            }
            MinMaxInt(dst, args, _) => {
                dst.accum(&mut f);
                for a in args {
                    a.accum(&mut f);
                }
            }
            MinMaxFloat(dst, args, _) => {
                dst.accum(&mut f);
                for a in args {
                    a.accum(&mut f);
                }
            }
            DfInt(_, dst, args) | RowHash(dst, args) => {
                dst.accum(&mut f);
                for a in args {
                    a.accum(&mut f);
                }
            }
            Bucket(dst, x, edges) => {
                dst.accum(&mut f);
                x.accum(&mut f);
                for e in edges {
                    e.accum(&mut f);
                }
            }
            DfColumns(dst, d, arr) => {
                dst.accum(&mut f);
                d.accum(&mut f);
                arr.accum(&mut f);
            }
            DfCol(dst, d, col, arr) => {
                dst.accum(&mut f);
                d.accum(&mut f);
                col.accum(&mut f);
                arr.accum(&mut f);
            }
            DfRow(dst, d, i, arr) => {
                dst.accum(&mut f);
                d.accum(&mut f);
                i.accum(&mut f);
                arr.accum(&mut f);
            }
            DfToMap(dst, d, key, val, arr) => {
                dst.accum(&mut f);
                d.accum(&mut f);
                key.accum(&mut f);
                val.accum(&mut f);
                arr.accum(&mut f);
            }
            DfFromArray(dst, arr, names) => {
                dst.accum(&mut f);
                arr.accum(&mut f);
                names.accum(&mut f);
            }
            Seq(dst, start, step, end) => {
                dst.accum(&mut f);
                start.accum(&mut f);
                step.accum(&mut f);
                end.accum(&mut f);
            }
            Uniq(dst, src, param) => {
                dst.accum(&mut f);
                src.accum(&mut f);
                param.accum(&mut f);
            }
            UniqInt(dst, src, param) => {
                dst.accum(&mut f);
                src.accum(&mut f);
                param.accum(&mut f);
            }
            UniqFloat(dst, src, param) => {
                dst.accum(&mut f);
                src.accum(&mut f);
                param.accum(&mut f);
            }
            Trim(dst, src, pat) => {
                dst.accum(&mut f);
                src.accum(&mut f);
                pat.accum(&mut f);
            }
            Truncate(dst, src, len, place_holder) => {
                dst.accum(&mut f);
                src.accum(&mut f);
                len.accum(&mut f);
                place_holder.accum(&mut f);
            }
            Parse(dst, text, template) => {
                dst.accum(&mut f);
                text.accum(&mut f);
                template.accum(&mut f);
            }
            RegexParse(dst, text, template) => {
                dst.accum(&mut f);
                text.accum(&mut f);
                template.accum(&mut f);
            }
            Grok(dst, text, pattern, defs) => {
                dst.accum(&mut f);
                text.accum(&mut f);
                pattern.accum(&mut f);
                defs.accum(&mut f);
            }
            Strtonum(dst, text) => {
                dst.accum(&mut f);
                text.accum(&mut f);
            }
            AwkStrtonum(dst, text, _) => {
                dst.accum(&mut f);
                text.accum(&mut f);
            }
            FormatBytes(dst, size) => {
                dst.accum(&mut f);
                size.accum(&mut f);
            }
            ToBytes(dst, text) => {
                dst.accum(&mut f);
                text.accum(&mut f);
            }
            StartsWith(dst, text, prefix) => {
                dst.accum(&mut f);
                text.accum(&mut f);
                prefix.accum(&mut f);
            }
            EndsWith(dst, text, suffix) => {
                dst.accum(&mut f);
                text.accum(&mut f);
                suffix.accum(&mut f);
            }
            TextContains(dst, text, child) => {
                dst.accum(&mut f);
                text.accum(&mut f);
                child.accum(&mut f);
            }
            EqIgnoreCase(dst, left, right) => {
                dst.accum(&mut f);
                left.accum(&mut f);
                right.accum(&mut f);
            }
            Capitalize(dst, text) => {
                dst.accum(&mut f);
                text.accum(&mut f);
            }
            UnCapitalize(dst, text) => {
                dst.accum(&mut f);
                text.accum(&mut f);
            }
            CamelCase(dst, text) => {
                dst.accum(&mut f);
                text.accum(&mut f);
            }
            KebabCase(dst, text) => {
                dst.accum(&mut f);
                text.accum(&mut f);
            }
            SnakeCase(dst, text) => {
                dst.accum(&mut f);
                text.accum(&mut f);
            }
            TitleCase(dst, text) => {
                dst.accum(&mut f);
                text.accum(&mut f);
            }
            PascalCase(dst, text) => {
                dst.accum(&mut f);
                text.accum(&mut f);
            }
            Figlet(dst, text) => {
                dst.accum(&mut f);
                text.accum(&mut f);
            }
            PadLeft(dst, text, len, pad) => {
                dst.accum(&mut f);
                text.accum(&mut f);
                len.accum(&mut f);
                pad.accum(&mut f);
            }
            PadRight(dst, text, len, pad) => {
                dst.accum(&mut f);
                text.accum(&mut f);
                len.accum(&mut f);
                pad.accum(&mut f);
            }
            PadBoth(dst, text, len, pad) => {
                dst.accum(&mut f);
                text.accum(&mut f);
                len.accum(&mut f);
                pad.accum(&mut f);
            }
            StrCmp(dst, text1, text2) => {
                dst.accum(&mut f);
                text1.accum(&mut f);
                text2.accum(&mut f);
            }
            Similar(dst, text1, text2) => {
                dst.accum(&mut f);
                text1.accum(&mut f);
                text2.accum(&mut f);
            }
            Mask(dst, text) => {
                dst.accum(&mut f);
                text.accum(&mut f);
            }
            Repeat(dst, text, n) | Wrap(dst, text, n) => {
                dst.accum(&mut f);
                text.accum(&mut f);
                n.accum(&mut f);
            }
            DefaultIfEmpty(dst, text, default_value) => {
                dst.accum(&mut f);
                text.accum(&mut f);
                default_value.accum(&mut f);
            }
            AppendIfMissing(dst, text, suffix) => {
                dst.accum(&mut f);
                text.accum(&mut f);
                suffix.accum(&mut f);
            }
            PrependIfMissing(dst, text, prefix) => {
                dst.accum(&mut f);
                text.accum(&mut f);
                prefix.accum(&mut f);
            }
            RemoveIfEnd(dst, text, suffix) => {
                dst.accum(&mut f);
                text.accum(&mut f);
                suffix.accum(&mut f);
            }
            RemoveIfBegin(dst, text, prefix) => {
                dst.accum(&mut f);
                text.accum(&mut f);
                prefix.accum(&mut f);
            }
            Quote(dst, text) => {
                dst.accum(&mut f);
                text.accum(&mut f);
            }
            DoubleQuote(dst, text) => {
                dst.accum(&mut f);
                text.accum(&mut f);
            }
            Words(dst, text) => {
                dst.accum(&mut f);
                text.accum(&mut f);
            }
            Lines(dst, text) => {
                dst.accum(&mut f);
                text.accum(&mut f);
            }
            TypeOfArray(_dst) => {}
            TypeOfNumber(_dst) => {}
            TypeOfString(dst, src, _) => {
                dst.accum(&mut f);
                src.accum(&mut f);
            }
            TypeOfUnassigned(_dst) => {}
            IsArrayTrue(dst) => {
                dst.accum(&mut f);
            }
            IsArrayFalse(dst) => {
                dst.accum(&mut f);
            }
            IsIntTrue(dst) => {
                dst.accum(&mut f);
            }
            IsIntFalse(dst) => {
                dst.accum(&mut f);
            }
            IsStrInt(dst, text) => {
                dst.accum(&mut f);
                text.accum(&mut f);
            }
            IsNumTrue(dst) => {
                dst.accum(&mut f);
            }
            IsNumFalse(dst) => {
                dst.accum(&mut f);
            }
            IsStrNum(dst, text) => {
                dst.accum(&mut f);
                text.accum(&mut f);
            }
            IsFormat(dst, format, text) => {
                dst.accum(&mut f);
                format.accum(&mut f);
                text.accum(&mut f);
            }
            IsNull(dst, text) => {
                dst.accum(&mut f);
                text.accum(&mut f);
            }
            StrToInt(ir, sr) | HexStrToInt(ir, sr) => {
                ir.accum(&mut f);
                sr.accum(&mut f);
            }
            StrToFloat(fr, sr) => {
                fr.accum(&mut f);
                sr.accum(&mut f);
            }
            FloatToInt(ir, fr) | FloatToBits(ir, fr) => {
                ir.accum(&mut f);
                fr.accum(&mut f);
            }
            IntToFloat(fr, ir) => {
                fr.accum(&mut f);
                ir.accum(&mut f);
            }
            AddInt(res, l, r) => {
                res.accum(&mut f);
                l.accum(&mut f);
                r.accum(&mut f);
            }
            AddFloat(res, l, r) => {
                res.accum(&mut f);
                l.accum(&mut f);
                r.accum(&mut f);
            }
            MulInt(res, l, r) => {
                res.accum(&mut f);
                l.accum(&mut f);
                r.accum(&mut f);
            }
            MulFloat(res, l, r) => {
                res.accum(&mut f);
                l.accum(&mut f);
                r.accum(&mut f);
            }
            MinusInt(res, l, r) => {
                res.accum(&mut f);
                l.accum(&mut f);
                r.accum(&mut f);
            }
            MinusFloat(res, l, r) => {
                res.accum(&mut f);
                l.accum(&mut f);
                r.accum(&mut f);
            }
            ModInt(res, l, r) => {
                res.accum(&mut f);
                l.accum(&mut f);
                r.accum(&mut f);
            }
            ModFloat(res, l, r) => {
                res.accum(&mut f);
                l.accum(&mut f);
                r.accum(&mut f);
            }
            Pow(res, l, r) | Div(res, l, r) => {
                res.accum(&mut f);
                l.accum(&mut f);
                r.accum(&mut f);
            }
            Not(res, ir) => {
                res.accum(&mut f);
                ir.accum(&mut f)
            }
            NotStr(res, sr, _) => {
                res.accum(&mut f);
                sr.accum(&mut f)
            }
            NegInt(res, ir) => {
                res.accum(&mut f);
                ir.accum(&mut f)
            }
            NegFloat(res, fr) => {
                res.accum(&mut f);
                fr.accum(&mut f)
            }
            Float1(_, dst, src) => {
                dst.accum(&mut f);
                src.accum(&mut f);
            }
            Float2(_, dst, x, y) => {
                dst.accum(&mut f);
                x.accum(&mut f);
                y.accum(&mut f);
            }
            Int1(_, dst, src) => {
                dst.accum(&mut f);
                src.accum(&mut f);
            }
            Int2(_, dst, x, y) => {
                dst.accum(&mut f);
                x.accum(&mut f);
                y.accum(&mut f);
            }
            Rand(res) => res.accum(&mut f),
            Srand(res, seed) => {
                res.accum(&mut f);
                seed.accum(&mut f)
            }
            ReseedRng(res) => res.accum(&mut f),
            StartsWithConst(res, s, _) => {
                res.accum(&mut f);
                s.accum(&mut f);
            }
            Concat(res, l, r) => {
                res.accum(&mut f);
                l.accum(&mut f);
                r.accum(&mut f);
            }
            ConcatN(res, args) => {
                res.accum(&mut f);
                for a in args {
                    a.accum(&mut f);
                }
            }
            Match(res, l, r) => {
                res.accum(&mut f);
                l.accum(&mut f);
                r.accum(&mut f);
            }
            IsMatch(res, l, r) => {
                res.accum(&mut f);
                l.accum(&mut f);
                r.accum(&mut f);
            }
            MatchConst(res, src, _) | IsMatchConst(res, src, _) => {
                res.accum(&mut f);
                src.accum(&mut f);
            }
            SubstrIndex(res, s, t) => {
                res.accum(&mut f);
                s.accum(&mut f);
                t.accum(&mut f);
            }
            SubstrLastIndex(res, s, t) => {
                res.accum(&mut f);
                s.accum(&mut f);
                t.accum(&mut f);
            }
            LastPart(res, s, sep) => {
                res.accum(&mut f);
                s.accum(&mut f);
                sep.accum(&mut f);
            }
            Strlen(res, s) => {
                res.accum(&mut f);
                s.accum(&mut f)
            }
            LenStr(res, s) => {
                res.accum(&mut f);
                s.accum(&mut f)
            }
            GSub(res, pat, s, in_s) | Sub(res, pat, s, in_s) => {
                res.accum(&mut f);
                pat.accum(&mut f);
                s.accum(&mut f);
                in_s.accum(&mut f);
            }
            GenSubDynamic(res, pat, s, how, in_s) => {
                res.accum(&mut f);
                pat.accum(&mut f);
                s.accum(&mut f);
                how.accum(&mut f);
                in_s.accum(&mut f);
            }
            GSubConst(res, _, s, in_s) | SubConst(res, _, s, in_s) => {
                res.accum(&mut f);
                s.accum(&mut f);
                in_s.accum(&mut f);
            }
            GenSubConst(res, _, s, how, in_s) => {
                res.accum(&mut f);
                s.accum(&mut f);
                how.accum(&mut f);
                in_s.accum(&mut f);
            }
            EscapeCSV(res, s) | EscapeTSV(res, s) => {
                res.accum(&mut f);
                s.accum(&mut f);
            }
            Substr(res, base, l, r) => {
                res.accum(&mut f);
                base.accum(&mut f);
                l.accum(&mut f);
                r.accum(&mut f);
            }
            CharAt(res, text, index) => {
                res.accum(&mut f);
                text.accum(&mut f);
                index.accum(&mut f);
            }
            Chars(res, text) => {
                res.accum(&mut f);
                text.accum(&mut f);
            }
            LTFloat(res, l, r) => {
                res.accum(&mut f);
                l.accum(&mut f);
                r.accum(&mut f);
            }
            LTInt(res, l, r) => {
                res.accum(&mut f);
                l.accum(&mut f);
                r.accum(&mut f);
            }
            CmpStr { dst, l, r, .. } => {
                dst.accum(&mut f);
                l.accum(&mut f);
                r.accum(&mut f)
            }
            CmpStrNum { dst, s, n, .. } => {
                dst.accum(&mut f);
                s.accum(&mut f);
                n.accum(&mut f)
            }
            LTStr(res, l, r) => {
                res.accum(&mut f);
                l.accum(&mut f);
                r.accum(&mut f);
            }
            GTFloat(res, l, r) => {
                res.accum(&mut f);
                l.accum(&mut f);
                r.accum(&mut f);
            }
            GTInt(res, l, r) => {
                res.accum(&mut f);
                l.accum(&mut f);
                r.accum(&mut f);
            }
            GTStr(res, l, r) => {
                res.accum(&mut f);
                l.accum(&mut f);
                r.accum(&mut f);
            }
            LTEFloat(res, l, r) => {
                res.accum(&mut f);
                l.accum(&mut f);
                r.accum(&mut f);
            }
            LTEInt(res, l, r) => {
                res.accum(&mut f);
                l.accum(&mut f);
                r.accum(&mut f);
            }
            LTEStr(res, l, r) => {
                res.accum(&mut f);
                l.accum(&mut f);
                r.accum(&mut f);
            }
            GTEFloat(res, l, r) => {
                res.accum(&mut f);
                l.accum(&mut f);
                r.accum(&mut f);
            }
            GTEInt(res, l, r) => {
                res.accum(&mut f);
                l.accum(&mut f);
                r.accum(&mut f);
            }
            GTEStr(res, l, r) => {
                res.accum(&mut f);
                l.accum(&mut f);
                r.accum(&mut f);
            }
            EQFloat(res, l, r) => {
                res.accum(&mut f);
                l.accum(&mut f);
                r.accum(&mut f);
            }
            EQInt(res, l, r) => {
                res.accum(&mut f);
                l.accum(&mut f);
                r.accum(&mut f);
            }
            EQStr(res, l, r) => {
                res.accum(&mut f);
                l.accum(&mut f);
                r.accum(&mut f);
            }
            SetColumn(dst, src) => {
                dst.accum(&mut f);
                src.accum(&mut f)
            }
            GetColumn(dst, src) => {
                dst.accum(&mut f);
                src.accum(&mut f)
            }
            JoinCSV(dst, start, end) | JoinTSV(dst, start, end) => {
                dst.accum(&mut f);
                start.accum(&mut f);
                end.accum(&mut f);
            }
            RecordCSV(dst) | RecordTSV(dst) => dst.accum(&mut f),
            JoinColumns(dst, start, end, sep) => {
                dst.accum(&mut f);
                start.accum(&mut f);
                end.accum(&mut f);
                sep.accum(&mut f);
            }
            ToUpperAscii(dst, src) | ToLowerAscii(dst, src) => {
                dst.accum(&mut f);
                src.accum(&mut f);
            }
            SplitInt(flds, to_split, arr, pat) => {
                flds.accum(&mut f);
                to_split.accum(&mut f);
                arr.accum(&mut f);
                pat.accum(&mut f);
            }
            SplitStr(flds, to_split, arr, pat) => {
                flds.accum(&mut f);
                to_split.accum(&mut f);
                arr.accum(&mut f);
                pat.accum(&mut f);
            }
            SplitIntConst(flds, to_split, arr, _) => {
                flds.accum(&mut f);
                to_split.accum(&mut f);
                arr.accum(&mut f);
            }
            SplitStrConst(flds, to_split, arr, _) => {
                flds.accum(&mut f);
                to_split.accum(&mut f);
                arr.accum(&mut f);
            }
            SplitSeps {
                res,
                to_split,
                arr_ty,
                arr,
                pat,
                seps_ty,
                seps,
                ..
            } => {
                res.accum(&mut f);
                to_split.accum(&mut f);
                f(*arr, *arr_ty);
                pat.accum(&mut f);
                f(*seps, *seps_ty);
            }
            MatchArrStr(res, s, pat, arr, subsep) => {
                res.accum(&mut f);
                s.accum(&mut f);
                pat.accum(&mut f);
                arr.accum(&mut f);
                subsep.accum(&mut f);
            }
            Sprintf { dst, fmt, args, .. } => {
                dst.accum(&mut f);
                fmt.accum(&mut f);
                for (reg, ty) in args.iter().cloned() {
                    f(reg, ty);
                }
            }
            Printf {
                output, fmt, args, ..
            } => {
                if let Some((path_reg, _)) = output {
                    path_reg.accum(&mut f);
                }
                fmt.accum(&mut f);
                for (reg, ty) in args.iter().cloned() {
                    f(reg, ty);
                }
            }
            PrintAll { output, args } => {
                if let Some((path_reg, _)) = output {
                    path_reg.accum(&mut f);
                }
                for reg in args {
                    reg.accum(&mut f)
                }
            }
            Close(dst, file) | Fflush(dst, file) => {
                dst.accum(&mut f);
                file.accum(&mut f)
            }
            RunCmd(dst, cmd) => {
                dst.accum(&mut f);
                cmd.accum(&mut f);
            }
            RunCmd2(dst, cmd) => {
                dst.accum(&mut f);
                cmd.accum(&mut f);
            }
            Exit(code) => code.accum(&mut f),
            SetExit(code, keep) => {
                code.accum(&mut f);
                keep.accum(&mut f);
            }
            Exiting(dst) => dst.accum(&mut f),
            TryScope(dst, begin) => {
                dst.accum(&mut f);
                begin.accum(&mut f);
            }
            Lookup {
                map_ty,
                dst,
                map,
                key,
            } => {
                let (k, v) = (map_ty.key().unwrap(), map_ty.val().unwrap());
                f(*dst, v);
                f(*key, k);
                f(*map, *map_ty);
            }
            Contains {
                map_ty,
                dst,
                map,
                key,
            } => {
                let k = map_ty.key().unwrap();
                f(*dst, Ty::Int);
                f(*key, k);
                f(*map, *map_ty);
            }
            Delete { map_ty, map, key } => {
                let k = map_ty.key().unwrap();
                f(*key, k);
                f(*map, *map_ty);
            }
            Clear { map_ty, map } => f(*map, *map_ty),
            Asort {
                res,
                src_ty,
                src,
                dst_ty,
                dst,
                how,
                ..
            } => {
                res.accum(&mut f);
                f(*src, *src_ty);
                f(*dst, *dst_ty);
                how.accum(&mut f);
            }
            Asorti {
                res,
                src_ty,
                src,
                dst_ty,
                dst,
                how,
            } => {
                res.accum(&mut f);
                f(*src, *src_ty);
                f(*dst, *dst_ty);
                how.accum(&mut f);
            }
            ArrayStat {
                res,
                map_ty,
                map,
                kind,
                q,
            } => {
                res.accum(&mut f);
                f(*map, *map_ty);
                kind.accum(&mut f);
                q.accum(&mut f);
            }
            ArrayCountDistinct { res, map_ty, map } => {
                res.accum(&mut f);
                f(*map, *map_ty);
            }
            ArrayArg {
                res,
                map_ty,
                map,
                dir,
            } => {
                res.accum(&mut f);
                f(*map, *map_ty);
                dir.accum(&mut f);
            }
            ArrayTop {
                res,
                map_ty,
                map,
                k,
            } => {
                res.accum(&mut f);
                f(*map, *map_ty);
                k.accum(&mut f);
            }
            Len { map_ty, map, dst } => {
                f(*dst, Ty::Int);
                f(*map, *map_ty);
            }
            IterBegin { map_ty, map, dst } => {
                f(*dst, map_ty.key_iter().unwrap());
                f(*map, *map_ty);
            }
            Store {
                map_ty,
                map,
                key,
                val,
            } => {
                f(*map, *map_ty);
                f(*key, map_ty.key().unwrap());
                f(*val, map_ty.val().unwrap());
            }
            IncInt {
                map_ty,
                map,
                key,
                dst,
                by,
            } => {
                f(*map, *map_ty);
                f(*key, map_ty.key().unwrap());
                f(*dst, map_ty.val().unwrap());
                by.accum(&mut f);
            }
            IncFloat {
                map_ty,
                map,
                key,
                dst,
                by,
            } => {
                f(*map, *map_ty);
                f(*key, map_ty.key().unwrap());
                f(*dst, map_ty.val().unwrap());
                by.accum(&mut f);
            }
            LoadVarStr(dst, _var) => dst.accum(&mut f),
            StoreVarStr(_var, src) => src.accum(&mut f),
            LoadVarInt(dst, _var) => dst.accum(&mut f),
            StoreVarInt(_var, src) => src.accum(&mut f),
            LoadVarIntMap(dst, _var) => dst.accum(&mut f),
            StoreVarIntMap(_var, src) => src.accum(&mut f),
            LoadVarStrMap(dst, _var) => dst.accum(&mut f),
            StoreVarStrMap(_var, src) => src.accum(&mut f),
            LoadVarStrStrMap(dst, _var) => dst.accum(&mut f),
            StoreVarStrStrMap(_var, src) => src.accum(&mut f),

            LoadSlot { ty, dst, .. } => f(*dst, *ty),
            StoreSlot { ty, src, .. } => f(*src, *ty),

            IterHasNext { iter_ty, dst, iter } => {
                f(*dst, Ty::Int);
                f(*iter, *iter_ty);
            }
            IterGetNext { iter_ty, dst, iter } => {
                f(*dst, iter_ty.iter().unwrap());
                f(*iter, *iter_ty);
            }
            Mov(ty, dst, src) => {
                f(*dst, *ty);
                f(*src, *ty);
            }
            AllocMap(ty, reg) => f(*reg, *ty),
            ReadErr(dst, file, _) => {
                dst.accum(&mut f);
                file.accum(&mut f)
            }
            NextLine(dst, file, _) => {
                dst.accum(&mut f);
                file.accum(&mut f)
            }
            ReadErrStdin(dst) => dst.accum(&mut f),
            NextLineStdin(dst) => dst.accum(&mut f),
            JmpIf(cond, _lbl) => cond.accum(&mut f),
            Push(ty, reg) => f(*reg, *ty),
            Pop(ty, reg) => f(*reg, *ty),
            SetFI(key, val) => {
                key.accum(&mut f);
                val.accum(&mut f);
            }
            UpdateUsedFields() | NextFile() | NextLineStdinFused() | Call(_) | Jmp(_) | Ret => {}
        }
    }
}
