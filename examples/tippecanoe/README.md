`01-preset.sh`

```bash
#!/usr/bin/env bash
set -euo pipefail

SRC=open-buildings.parquet
if [ ! -f "$SRC" ]; then
  curl -fsSLO "https://github.com/geoparquet-io/tylertoo/releases/download/fixtures-v1/$SRC"
fi

tylertoo tiles "$SRC" andorra.pmtiles --preset tippecanoe --layer-name buildings
tylertoo stats andorra.pmtiles
```

```text
...
✓ Converted open-buildings.parquet → andorra.pmtiles
  86 tiles across z0..z14 in 0.05s
...
 z  tiles   total   mean    p50     p99     max
 7      1     298    298    298     298     298
 8      1     690    690    690     690     690
 9      2   2,815  1,407  1,043   1,772   1,772
10      2   7,715  3,857  2,490   5,225   5,225
11      2  16,151  8,075  4,780  11,371  11,371
12      7  26,305  3,757  2,027  14,528  14,528
13     20  34,966  1,748    401  13,733  13,733
14     51  44,117    865    333   9,032   9,032

Largest 10 tile(s):
 z     x     y   bytes
12  2066  1511  14,528
13  4133  3023  13,733
11  1033   755  11,371
14  8267  6046   9,032
12  2067  1512   5,729
10   516   377   5,225
13  4135  3024   5,001
14  8266  6046   4,993
11  1033   756   4,780
14  8270  6048   4,667
```
