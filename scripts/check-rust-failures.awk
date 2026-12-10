# A separate report for each libtest binary, even when names repeat.
function failed(n) {
    if (n != "" && !seen[n]++) order[++count] = n
}
function flush(    i,n) {
    for (i = 1; i <= count; i++) {
        n = order[i]
        print "FAIL " n
        if (detail[n] != "") printf "%s", detail[n]
        else print "    (no panic location in test output)"
        delete seen[n]
        delete detail[n]
        delete order[i]
    }
    for (n in detail) delete detail[n]
    count = 0
    name = pending = ""
    listing = 0
}
/^[[:space:]]*---- .* stdout ----[[:space:]]*$/ {
    name = $0
    sub(/^[[:space:]]*---- /, "", name)
    sub(/ stdout ----[[:space:]]*$/, "", name)
    failed(name)
    pending = ""
    listing = 0
    next
}
/^failures:[[:space:]]*$/ { name = pending = ""; listing = 1; next }
/^test result:/ {
    if ($3 == "FAILED.") {
        if (count < $6) print "    WARNING: incomplete failure output; see cargo output below"
    }
    flush()
    next
}
/^test .* \.\.\. FAILED[[:space:]]*$/ {
    n = $0
    sub(/^test /, "", n)
    sub(/ \.\.\. FAILED[[:space:]]*$/, "", n)
    failed(n)
    next
}
/ --- FAILED[[:space:]]*$/ {
    # Terse progress can put dots immediately before the name.
    n = $0
    sub(/^\.*[[:space:]]*/, "", n)
    sub(/ --- FAILED[[:space:]]*$/, "", n)
    failed(n)
    next
}
/panicked at/ {
    if (name != "") n = name
    else if ($0 ~ /thread '[^']+'/) {
        n = $0
        sub(/^.*thread '/, "", n)
        sub(/'.*$/, "", n)
    } else next
    detail[n] = detail[n] "    " $0 "\n"
    pending = n
    next
}
pending != "" {
    detail[pending] = detail[pending] "    " $0 "\n"
    pending = ""
    next
}
listing && /^[[:space:]]+[^[:space:]]/ {
    n = $0
    sub(/^[[:space:]]+/, "", n)
    sub(/[[:space:]]+$/, "", n)
    failed(n)
}
END { flush() }
