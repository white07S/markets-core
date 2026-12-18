from markets_core.originals import keep


def test_a_file_is_kept_once_and_a_changed_one_beside_it(tmp_path):
    path, digest = keep(tmp_path, "lse-pre", "2026-01-05", "XLON-pre-2026-01-05T10_00.csv", b"a;b\n")
    assert path == tmp_path / "lse-pre" / "2026-01-05" / "XLON-pre-2026-01-05T10_00.csv"
    assert path.read_bytes() == b"a;b\n" and len(digest) == 64

    again, same = keep(tmp_path, "lse-pre", "2026-01-05", "XLON-pre-2026-01-05T10_00.csv", b"a;b\n")
    assert (again, same) == (path, digest)

    other, changed = keep(tmp_path, "lse-pre", "2026-01-05", "XLON-pre-2026-01-05T10_00.csv", b"a;c\n")
    assert other.name == f"XLON-pre-2026-01-05T10_00.csv.{changed}" and changed != digest
    assert path.read_bytes() == b"a;b\n"  # the first version is never overwritten
    assert sorted(p.name for p in path.parent.iterdir()) == sorted([path.name, other.name])  # no temp left
