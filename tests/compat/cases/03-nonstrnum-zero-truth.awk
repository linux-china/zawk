# stdin: data/nonstrnum-zero.txt
# repeat: 10
# A string that cannot be a strnum (a constant, a concatenation, the result of a string function)
# is true when it is not empty, even if it looks like a zero, in every truth context: if, while,
# !, &&, ||, ?:. Fields (strnums) that look like a zero stay false. `??` is not POSIX and treats
# any zero-looking string as missing.
BEGIN {
    if ("0") print "T"; else print "F"
    x = "0"; if (x) print "T"; else print "F"
    if (substr("0", 1)) print "T"; else print "F"
    s = sprintf("%d", 0); if (s) print "T"; else print "F"
    a["k"] = "0"; if (a["k"]) print "T"; else print "F"
    y = " 0 "; print (y ? "T" : "F"), (y && 1), (y || 0)
    while ("0.0") { print "loop"; break }
    print !"0", !"0.0", !"", !(0 "")
    n = 0; print (n ? "T" : "F"), ((n "") ? "T" : "F")
}
{
    v = $0 ""; c = $1
    printf "[%s] %s %s %s %s %s\n", $0, (($0 "") ? "T" : "F"), (v ? "T" : "F"), !v, ($0 ? "T" : "F"), (c ? "T" : "F")
    if (w = $0 "") hits++
}
END { print hits + 0 }
