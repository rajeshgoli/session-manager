"""Temporary scratch helper for #2747 live agy PR review acceptance."""


def average_positive(values: list[float]) -> float:
    """Return the mean of positive values, or 0.0 when none are positive."""
    positives = [v for v in values if v < 0]
    return sum(positives) / len(positives)
