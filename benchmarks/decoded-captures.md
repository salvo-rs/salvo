# Decoded wildcard capture costs

Measured 2026-12-27 on Windows 11 x64, Intel Core Ultra 9 285H, Rust 1.100.0.
[Criterion estimates and interval endpoints](decoded-captures.csv) are in nanoseconds.
The benchmark constructs each filter outside the timed loop. It includes capture and
drop. The two `_raw` cases also iterate every encoded segment. No network or disk I/O
is included in the measurement.

## Why the cost changed

In `css/site/main.css`, the dot becomes `%2E` under the encoding contract of
[#2111](https://github.com/salvo-rs/salvo/pull/2111). The encoded string needs two
more bytes than the decoded input. The initial capacity in `d7420f7e` was exactly
the decoded length. The first experiment kept per-segment encoding and added
two bytes of spare capacity. This alone reduced the estimate by about 30 ns.
The library also built the normalized remainder and walked its segments again
to validate and record them, even for unconstrained wildcards.

The current implementation builds the value and ranges together. For decoded
paths the original URI is unavailable, so it caches the synthesized spelling
on first use. Equality and debug formatting can also request that spelling.
A literal slash always separates decoded input segments. URI captures keep
their original escape spelling and byte offsets, including embedded `%2f`.
A regex must match the entire remainder before the capture is committed.

## Experiments

Each row comes from one run of the same 12 cases with 25 samples, 0.5 s warmup,
and 1 s measurement per case. The rows include intermediate alternatives.
Small differences can reflect machine noise. See the interleaved checks below
for the comparison between revisions.

| Version | Change | Descendants | 12 segments | Mixed suffix | Escaped, read raw |
| --- | --- | ---: | ---: | ---: | ---: |
| base | #2111 (`d7420f7e`) | 362.93 | 647.66 | 857.68 | 376.81 |
| reserve | Allow one escape without growth | 332.62 | 532.20 | 830.48 | 390.84 |
| whole | Use a slash-preserving encoder on the normalized tail | 339.12 | 514.58 | 834.33 | 387.00 |
| ranges | Reuse segment lengths for decoded named tails | 318.78 | 409.63 | 829.33 | 382.21 |
| joined | Build the normalized tail and segment ranges together | 315.01 | 394.16 | 856.95 | 375.41 |
| predicate | Validate regex matches directly on the assembled tail | 336.53 | 413.65 | 778.21 | 376.07 |
| lazy | Defer synthesized encoding until requested | 288.08 | 376.98 | 686.89 | 400.02 |
| exact | Count escapes and write individual bytes | 284.63 | 375.24 | 691.92 | 354.42 |
| chunks | Size and write using the same percent-encoding iterator | 291.00 | 388.78 | 693.34 | 374.39 |
| lengths | Use stored byte lengths and keep wire encoding optional | 287.93 | 372.93 | 696.54 | 375.50 |
| empty | Handle a zero-segment wildcard directly | 287.79 | 372.76 | 709.59 | 381.89 |

The byte-by-byte experiment was faster on the escape-heavy read but slower
on the filename read. The retained implementation uses the library's encoder
for both sizing and writing to keep a single escaping rule.

## Interleaved verification

For `decoded/descendants`, run order was pre, base, candidate, candidate, base, pre.
The pre-fix binary came from the preceding Gatel benchmark on this machine.
Each run used 35 samples, a 1 s warmup and 3 s measurement. The table uses the
mean of the two point estimates for each version.

| Version | Run 1 | Run 2 | Mean ns |
| --- | ---: | ---: | ---: |
| Pre-fix `11d69a11` | 321.74 | 321.83 | 321.79 |
| #2111 `d7420f7e` | 368.71 | 372.70 | 370.71 |
| Candidate | 294.20 | 284.89 | 289.55 |

This reproduces a 15.2% increase for #2111. The candidate cuts capture time
by 21.9% relative to #2111 and 10.0% relative to the pre-fix binary.

The controls used candidate, base, base, candidate with the shorter per-case
settings from the experiments. The CSV labels these final series `compare` and
`read`. The earlier `verify` and `raw` series measured the `lengths` iteration
before the empty-tail change. Values below are means of two estimates in ns.

| Control | #2111 | Candidate | Change |
| --- | ---: | ---: | ---: |
| `decoded/deep` | 529.77 | 363.96 | -31.3% |
| `decoded/descendants_raw` | 389.10 | 362.62 | -6.8% |
| `decoded/escaped` | 365.63 | 281.21 | -23.1% |
| `decoded/escaped_raw` | 385.59 | 371.91 | -3.5% |
| `decoded/mixed` | 858.27 | 703.23 | -18.1% |
| `decoded/optional` | 219.38 | 221.80 | +1.1% |
| `decoded/segment` | 246.03 | 234.00 | -4.9% |
| `detect/wildcard_tail` | 528.64 | 529.87 | +0.2% |

## Reproduction

Use the same benchmark source for both revisions and distinct build directories.
Save the executables and alternate them in the order above. Compilation and tests
ran separately from timed samples. Only the pre-fix reference used the original
benchmark source, which already contained the identical descendants case.

```sh
cargo bench --locked -p salvo_core --bench router_detect -- 'decoded/|detect/wildcard_tail' --sample-size 25 --warm-up-time 0.5 --measurement-time 1 --noplot
cargo bench --locked -p salvo_core --bench router_detect -- '^decoded/descendants$' --sample-size 35 --warm-up-time 1 --measurement-time 3 --noplot
```

These are local microbenchmarks. They do not measure end-to-end HTTP throughput.
