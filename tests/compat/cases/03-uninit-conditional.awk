# stdin: data/emp.data
# An uninitialized branch of `c ? t : f` is "" where the conditional is read as a string, not "0".
function none(c) { if (c) return 1 }
function get() { return gv }
function loc(c,  p) { return "[" (c ? 1 : p) "]" }
function pr(c,  p) { print (c ? 1 : p), length(c ? 1 : p) }
BEGIN {
    # never assigned, assigned later, array elements, function results, nested conditionals
    print "[" (0 ? 1 : never) "]", "[" (0 ? 1 : x) "]", "[" (1 ? x : 1) "]", "[" (1 ? 1 : x) "]"
    print "[" (0 ? 1 : nomap[1]) "]", (1 in nomap), "[" (0 ? 1 : a["k"]) "]", ("k" in a)
    print "[" (0 ? 1 : none(0)) "]", "[" (0 ? 1 : none(1)) "]", "[" (0 ? 1 : get()) "]"
    print "[" (0 ? 1 : 0 ? 2 : x) "]", "[" (1 ? (1 ? x : 2) : 3) "]", "[" (0 ? x : 1 ? y : z) "]"
    print loc(0), loc(1); pr(0); pr(1)
    # each place that reads a string
    print (0 ? 1 : x); print (0 ? 1 : x), "end"
    print length(0 ? 1 : x), length(0 ? 1 : a["j"]), length(1 ? 12 : x)
    printf "[%s] [%d] [%5s] [%.1f]\n", (0 ? 1 : x), (0 ? 1 : x), (0 ? 1 : x), (0 ? 1 : x)
    s = sprintf("<%s>", (0 ? 1 : x)); print s
    print ((0 ? 1 : x) == ""), ((0 ? 1 : x) == "0"), ((0 ? 1 : x) ~ /^$/), ("" < (0 ? 1 : x))
    print toupper(0 ? 1 : x) "|" substr((0 ? 1 : x), 1) "|" index((0 ? 1 : x), "0")
    # as a number it is 0
    print (0 ? 1 : x) + 1, -(0 ? 1 : x), ((0 ? 1 : x) == 0)
    # numbers: OFMT in print, CONVFMT elsewhere
    OFMT = "%.2f"; CONVFMT = "%.3f"
    print (1 ? 3.14159 : x), (1 ? 3.14159 : x) "", (0 ? x : 2 ^ 31), (0 ? x : 1e6 * 3)
    x = 2.71828; y = 5; gv = 7; a["k"] = 0.12345
    print (0 ? 1 : x), "[" (0 ? 1 : x) "]", length(0 ? 1 : x), (0 ? 1 : a["k"]), (0 ? 1 : get())
    print "[" (0 ? x : 1 ? y : z) "]", "[" (0 ? x : 0 ? y : z) "]"
    # the operands are evaluated from left to right, and only one branch is
    i = 1; print (1 ? i : x), i++, (1 ? i : x), (0 ? i++ : u), i
    if (0) z = 1
}
NR <= 4 { print $1, (seen[$3] ? seen[$3] : last); seen[$3] = NR; last = 3 }
END { print (NR ? last : x), "[" (NR ? "" : last) "]", "[" (NR ? $1 : last) "]" }
