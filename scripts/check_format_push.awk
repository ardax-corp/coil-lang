# These fixtures print one ASCII decimal string with no trailing newline.
# MIR and WASI pass each rendered byte to the helper. Native code with
# enough capacity can write all bytes inline.
$1 == "word-push" && $2 == "rust" { bad++ }
$1 == "generic-push" {
    if ($0 !~ /^generic-push coil byte 0 [0-9]+$/ || $5 > 127) bad++
    bytes = bytes sprintf("%c", $5)
}
END {
    if (bad || (bytes != "" || !inline) && ("x" bytes != "x" expected)) exit 1
}
