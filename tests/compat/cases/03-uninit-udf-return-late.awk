# stdin: data/emp.data
# The result of a function that returns a global variable is stored into a variable. The type of
# the argument (a field, a concatenation, an unassigned variable) is only known in the middle of
# type inference, after the type of the global. Each call has its own function and global: other
# calls of the same function can hide a missed update.
function by_field(k) { return total1 }
function by_concat(k) { return total2 }
function by_unset(k) { return total3 }
function by_const(k) { return total4 }
function by_nr(k) { return total5 }
function inner(k) { return total6 }
function nested(k) { return inner(k) }
function to_elem(k) { return total7 }
function before(k) { return total8 }
function text(k) { return name }
{
    total1 += $3; t1 = by_field($1)
    print "[" t1 "]", length(t1), (t1 == "")
    total2 += $3; t2 = by_concat($1 "x")
    print "[" t2 "]", length(t2), (t2 == "")
    total3 += $3; t3 = by_unset(nope)
    print "[" t3 "]", length(t3), (t3 == "")
    total4 += $3; t4 = by_const(1)
    print "[" t4 "]", length(t4), (t4 == "")
    total5 += $3; t5 = by_nr(NR)
    print "[" t5 "]", length(t5), (t5 == "")
    total6 += $3; t6 = nested($1)
    print "[" t6 "]", length(t6), (t6 == "")
    total7 += $3; elem[1] = to_elem($1)
    print "[" elem[1] "]", length(elem[1]), (elem[1] == "")
    # Not assigned yet for the first record: still "".
    t8 = before($1); total8 += $3
    print "[" t8 "]", length(t8), (t8 == "")
    t9 = text($1); name = $1
    print "[" t9 "]", length(t9), (t9 == "")
}
