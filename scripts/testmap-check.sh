#!/bin/sh
# Verify docs/port/TESTMAP.md names every Go test file of the port blueprint and
# every upstream test file named in the inventories (contract → translated,
# internal → reason). Brace groups (`a/{b,c}_test.go`) are expanded on both sides.
# Usage: scripts/testmap-check.sh [GO_PORT_DIR]   (default /tmp/hermes-go-port)
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)
go=${1:-/tmp/hermes-go-port}
[ -d "$go" ] || { echo "testmap-check: Go port not found at $go" >&2; exit 2; }
cd "$root"
(cd "$go" && find . -name '*_test.go' -not -path './vendor/*' | sed 's|^\./||' | sort) | perl -e '
  sub expand { my $s = shift;
    return ($s) unless $s =~ /^(.*?)\{([^{}]*)\}(.*)$/s;
    my ($p, $m, $r) = ($1, $2, $3); map { expand("$p$_$r") } split /,/, $m, -1 }
  my $tm = do { local $/; open my $f, "<", "docs/port/TESTMAP.md" or die "testmap-check: docs/port/TESTMAP.md missing\n"; <$f> };
  $tm .= "\n" . join("\n", map { expand($_) } $tm =~ /([\w.\/*-]*\{[^{}`|]*\}[\w.\/{},-]*)/g);
  my @go = map { chomp; $_ } <STDIN>; my (%n, $miss);
  $n{s|.*/||r}++ for @go;
  for my $p (@go) { my @c = split m|/|, $p;
    # a basename shared by several Go files must be qualified by enough directories to be unique
    next if grep { index($tm, join("/", @c[$_..$#c])) >= 0 } 0 .. ($n{$c[-1]} == 1 ? $#c : $#c - 1);
    print "missing Go test file: $p\n"; $miss++ }
  my %want; for my $inv (glob "docs/port/inventory/inv-*.md") {
    my $t = do { local $/; open my $f, "<", $inv; <$f> };
    for my $tok (grep { /test_/ } $t =~ /((?:[\w.\/-]|\{[^{}`|\s]*\})+\.py)/g) {
      $want{$_} = 1 for grep { /^test_\w+\.py$/ } map { s|.*/||r } expand($tok) } }
  for my $f (sort keys %want) { next if index($tm, $f) >= 0; print "missing upstream test file: $f\n"; $miss++ }
  printf "testmap-check: %d Go files, %d upstream files, %d missing\n", scalar @go, scalar keys %want, $miss // 0;
  exit($miss ? 1 : 0);'
