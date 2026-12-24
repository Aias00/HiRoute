"""Shared failure for incomplete management backup admission or drain."""


class NotDrained(RuntimeError):
    """The cut cannot be taken or used."""
