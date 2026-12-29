"""Pytest configuration for tylertoo tests."""

import os
import random

from hypothesis import settings

# A pull request runs the same cases every time. The nightly run draws new
# ones: its seed is in the header, to pass back as --hypothesis-seed.
settings.register_profile("pr", max_examples=30, deadline=None, derandomize=True)
settings.register_profile("nightly", max_examples=2000, deadline=None)
PROFILE = os.environ.get("HYPOTHESIS_PROFILE", "pr")
settings.load_profile(PROFILE)


def pytest_configure(config):
    """Register custom markers."""
    config.addinivalue_line(
        "markers",
        "integration: mark test as integration test (may require fixtures)",
    )
    if PROFILE == "nightly" and config.option.hypothesis_seed is None:
        config.option.hypothesis_seed = str(random.getrandbits(32))


def pytest_report_header(config):
    seed = config.option.hypothesis_seed
    return f"hypothesis profile: {PROFILE}, --hypothesis-seed={seed}"
