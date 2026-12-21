# A global variable or array element only assigned numbers, returned by a user-defined function
# before its first assignment, is "" where the result is read as a string, not "0".
function get() { return gv }
function elem(k) { return arr[k] }
function chain() { return get() }
function pick(c) { return c ? 1 : gv }
function first(c) { if (c) return 7; return gv }
BEGIN {
    print "[" get() "]", length(get())
    if (get() == "") print "empty"; else print "notempty"
    printf "<%s>\n", get()
    x = get(); print "[" x "]"
    print "[" chain() "]", "[" pick(0) "]", "[" pick(1) "]", "[" first(0) "]", "[" first(1) "]"
    print "[" elem("k") "]", length(elem("k")), ("k" in arr)
    n = arr["j"] + 0
    print "[" elem("j") "]"
    print get() + 0, elem("k") + 1
    gv = 3; arr["k"] = 5
    print "[" get() "]", length(get()), "[" chain() "]", "[" pick(0) "]", "[" elem("k") "]"
    x = get(); print "[" x "]"
}
