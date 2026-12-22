# stdin: data/three-lines.txt
# A global variable that is only read as a condition, and not assigned in any function that is
# called, is always uninitialized (a debug switch without `-v DEBUG=1`).
function log_debug(s) { if (DEBUG) print "debug", s }
function pick() { return flag ? "set" : "unset" }
function loop() { while (busy) print "busy"; do n++; while (busy); return n }
function never_called() { off = 1; hidden = "x"; busy = 1 }
BEGIN {
    if (DEBUG) print "debug begin"
    log_debug("begin")
    if (off) print "off"; else print "not off"
    while (off) print "loop"
    for (; off; ) print "for"
    print (off ? 1 : 2), pick(), loop()
    if (off || DEBUG) print "or"
    if (off && DEBUG) print "and"
    # Only `hidden` itself is read here, but zawk tests whether it was assigned.
    print "[" hidden "]", length(hidden)
}
off { print "pattern" }
{ if (DEBUG) print "debug main"; log_debug($0); lines++ }
END { if (DEBUG) print "debug end"; print lines, pick() }
