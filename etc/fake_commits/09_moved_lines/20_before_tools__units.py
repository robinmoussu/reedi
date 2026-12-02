def parse_size(text):
    """Return the number of bytes of `text`, a number followed by `B`, `KiB` or `MiB`.

    >>> assert parse_size("512B") == 512
    >>> assert parse_size("4KiB") == 4096
    >>> assert parse_size("2MiB") == 2 * 1024 * 1024
    >>> sizes = [parse_size(text)
    ...          for text in ["1B", "1KiB", "1MiB"]]
    >>> assert sizes == [1, 1024, 1024 * 1024]
    """
    units = {"B": 1, "KiB": 1024, "MiB": 1024 * 1024}
    value = text.rstrip("BKMi")
    return int(value) * units[text[len(value):]]
