#!/bin/sh
# Rebuilds the README pictures from test data. Needs ffmpeg and ImageMagick.
set -eu
cd "$(dirname "$0")/../.."
cargo test --release readme_pictures -- --ignored
for tone in light dark; do
  # mpdecimate drops frames in which nothing moved.
  ffmpeg -v error -y -f concat -i "target/readme/$tone/list.txt" -fps_mode vfr -filter_complex \
    "scale=1200:-1:flags=lanczos,mpdecimate=hi=64:lo=64:frac=0,split[a][b];[a]palettegen=stats_mode=full[p];[b][p]paletteuse=dither=none:diff_mode=rectangle" \
    -loop 0 "docs/media/rewind-$tone.gif"
done
for f in docs/media/*.png; do magick "$f" -strip +dither -colors 256 -define png:exclude-chunks=date,time "PNG8:$f"; done
