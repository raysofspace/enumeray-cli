"""Invert the six samples in the example's fixed-size binary PGM format."""
import sys
from pathlib import Path

source, target = map(Path, sys.argv[1:])
header = b"P5\n3 2\n255\n"
with (source / "pixels.pgm").open("rb") as image:
    if image.read(len(header)) != header:
        raise SystemExit("Expected P5, dimensions 3 2 and max value 255 on separate lines")
    pixels = image.read(7)
    if len(pixels) != 6:
        raise SystemExit("Expected exactly six grayscale samples")
negative = bytes(255 - pixel for pixel in pixels)
(target / "negative.pgm").write_bytes(header + negative)
