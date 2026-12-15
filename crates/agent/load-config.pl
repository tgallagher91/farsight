# Points the PE header's load configuration entry at `_load_config_used`, which GNU ld
# 2.44 leaves empty, and checks that it makes the loader take static imports from System32.
# Usage: perl load-config.pl EXE ADDRESS, with the symbol's address as nm prints it.
use strict;
use warnings;
no warnings 'portable';

my ($exe, $vma) = @ARGV;
open(my $f, '+<:raw', $exe) or die "$exe: $!\n";
my $img = do { local $/; <$f> };
my $pe = unpack('V', substr($img, 0x3c, 4));
substr($img, $pe, 4) eq "PE\0\0" or die "$exe: not a PE file\n";
my $sections = unpack('v', substr($img, $pe + 6, 2));
my $opt = $pe + 24;
my $table = $opt + unpack('v', substr($img, $pe + 20, 2));
unpack('v', substr($img, $opt, 2)) == 0x20b or die "$exe: not PE32+\n";
unpack('V', substr($img, $opt + 108, 4)) > 10 or die "$exe: no load configuration entry\n";
my $rva = hex($vma) - unpack('Q<', substr($img, $opt + 24, 8));

my $off;
for my $i (0 .. $sections - 1) {
    my ($va, $raw_size, $raw) = unpack('V3', substr($img, $table + 40 * $i + 12, 12));
    $off = $raw + $rva - $va if $rva >= $va && $rva < $va + $raw_size;
}
defined $off or die "$exe: no section holds the load configuration\n";
my $size = unpack('V', substr($img, $off, 4));
my $flags = unpack('v', substr($img, $off + 0x4e, 2));
# LOAD_LIBRARY_SEARCH_SYSTEM32
$flags == 0x800 or die sprintf("%s: DependentLoadFlags is %#x, not 0x800\n", $exe, $flags);

substr($img, $opt + 112 + 10 * 8, 8) = pack('VV', $rva, $size);
seek($f, 0, 0) or die "$exe: $!\n";
print $f $img or die "$exe: $!\n";
close($f) or die "$exe: $!\n";
printf "%s: load configuration at %#x, %d bytes, DependentLoadFlags %#x\n", $exe, $rva, $size, $flags;
