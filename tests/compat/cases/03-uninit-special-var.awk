# stdin: data/three-lines.txt
# A global variable or array element only assigned the value of a numeric special variable
# (NR, FNR, NF, RSTART, RLENGTH, ARGC), directly or through a function or a conditional, is ""
# where it is read as a string before its first assignment, not "0".
function cur_nr() { return NR }
function cur_gnr() { return gnr }
{
    print "[" gnr "]", "[" gfnr "]", "[" gnf "]", "[" gstart "]", "[" glen "]", "[" gargc "]"
    print length(gnr), (gnr == "" ? "empty" : "notempty"), gnr + 0
    printf "<%s>\n", gnr
    print "[" arr["k"] "]", arr["k"] + 1, "[" fromfn "]", "[" cur_gnr() "]", "[" chosen "]"
    print "[" copy "]", "[" gfs "]"
    copy = gchain
    gnr = NR; gfnr = FNR; gnf = NF
    match($0, /2/); gstart = RSTART; glen = RLENGTH
    gargc = ARGC
    arr["k"] = NR
    fromfn = cur_nr()
    chosen = NR > 1 ? NR : 5
    gchain = NR
    gfs = FS
}
