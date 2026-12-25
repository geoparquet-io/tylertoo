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
 9      2   2,817  1,408  1,043   1,774   1,774
10      2   7,714  3,857  2,490   5,224   5,224
11      2  16,158  8,079  4,780  11,378  11,378
12      7  26,307  3,758  2,027  14,530  14,530
13     20  34,975  1,748    401  13,732  13,732
14     51  44,117    865    333   9,032   9,032

Largest 10 tile(s):
 z     x     y   bytes
12  2066  1511  14,530
13  4133  3023  13,732
11  1033   755  11,378
14  8267  6046   9,032
12  2067  1512   5,729
10   516   377   5,224
13  4135  3024   5,011
14  8266  6046   4,993
11  1033   756   4,780
14  8270  6048   4,667
```
