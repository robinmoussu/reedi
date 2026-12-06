"""Statistics about the hunks displayed by reedi.

The numbers are only used to choose the width of the line number
column, so they are computed once per hunk, when it is loaded.
"""


def line_number_width(first_line, line_count):
    """The number of digits of the largest line number of a hunk."""
    last_line = first_line + line_count - 1
    return len(str(last_line))


def total_lines(hunks):
    """The number of lines of all the `hunks`."""
    return sum(len(hunk) for hunk in hunks)
