"""Sphinx configuration for nixy-edge evidence records (requirements, hazards, limits).

Built by `python3 scripts/evidence_pack.py <component>`; see docs/evidence/README.md.
These records collect evidence. They do not certify anything.
"""

project = "nixy-edge evidence records"
extensions = ["sphinx_needs"]
exclude_patterns = ["README.md", "_build"]

needs_types = [
    {"directive": "req", "title": "Requirement", "prefix": "REQ-", "color": "#BFD8D2", "style": "node"},
    {"directive": "hazard", "title": "Hazard", "prefix": "HAZ-", "color": "#F2C5C5", "style": "node"},
    {"directive": "limit", "title": "Known limit", "prefix": "LIM-", "color": "#F5E6B8", "style": "node"},
]

# `tests`: comma-separated verification IDs. `<binary>::<test path>` is a cargo
# test (binary `lib` for unit tests, or the file name under tests/);
# `build::<name>` is a build listed for the component in components.json.
# `reviewed_by`: the person who reviewed the record, or `none`.
needs_fields = {
    "tests": {"description": "Comma-separated verification IDs", "nullable": True},
    "reviewed_by": {"description": "Person who reviewed the record, or none", "nullable": True},
    "source": {"description": "Code the record was derived from", "nullable": True},
}

needs_links = {
    "mitigated_by": {"incoming": "mitigates", "outgoing": "mitigated by"},
}

needs_id_required = True
needs_id_regex = r"^[A-Z]+-(REQ|HAZ|LIM)-[0-9]{3}$"
needs_build_json = True
