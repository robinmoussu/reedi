from tools.units import parse_size


def test_each_unit_is_parsed():
    assert parse_size("512B") == 512
    assert parse_size("4KiB") == 4096
    assert parse_size("2MiB") == 2 * 1024 * 1024


def test_sizes_of_several_texts():
    sizes = [parse_size(text)
             for text in ("1B", "1KiB", "1MiB")]
    assert sizes == [1, 1024, 1048576]
