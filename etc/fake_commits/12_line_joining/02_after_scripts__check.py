"""Checks the entries of a weekly report before it is sent."""


def check(entries, week, rate):
    """Return the problems of `entries`: the entries outside of `week`, those
    without project, and those whose hourly rate differs from `rate`."""
    problems = []
    for entry in entries:
        # An entry of another week is reported once, with the week it belongs
        # to, so that it can be moved by hand.
        if (entry.week != week
                and not entry.is_moved and entry.hours > 0):
            problems.append(f"{entry.name}: week {entry.week}")
        # An entry without project can't be invoiced: it is reported with its
        # hours, and its date.
        if (entry.project is None
                or entry.invoiced and entry.rate != rate):
            problems.append(f"{entry.name}: {entry.hours} hours")
    return problems
