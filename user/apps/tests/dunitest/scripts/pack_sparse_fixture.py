"""Pack each 64 KiB chunk as a presence byte followed by nonzero data."""

import sys

zeros = bytes(64 * 1024)
with open(sys.argv[1], "rb") as image, open(sys.argv[2], "wb") as packed:
    while chunk := image.read(len(zeros)):
        if len(chunk) != len(zeros):
            raise ValueError("fixture size must be a multiple of 64 KiB")
        if chunk == zeros:
            packed.write(b"\x00")
        else:
            packed.write(b"\x01")
            packed.write(chunk)
