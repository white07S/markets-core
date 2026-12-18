from markets_core.migrate import definition_hash


def test_definition_hash_preserves_whitespace_inside_literals_only():
    original = definition_hash("SELECT 'one  two';")
    assert original != definition_hash("SELECT 'one two';")
    assert original == definition_hash("-- comment\nSELECT   'one  two';")
