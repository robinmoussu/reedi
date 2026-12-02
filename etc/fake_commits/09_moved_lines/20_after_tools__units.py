def parse_size(text):
    """Return the number of bytes of `text`, a number followed by `B`, `KiB` or `MiB`."""
    units = {"B": 1, "KiB": 1024, "MiB": 1024 * 1024}
    value = text.rstrip("BKMi")
    return int(value) * units[text[len(value):]]
