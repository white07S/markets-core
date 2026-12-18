import gzip

import httpx

from markets_core.dmd import Client, FileRef, text
from markets_core.feeds import BY_ID

CATALOGUE = {
    "result": {
        "initialPayloadResponse": {
            "fileDetails": {
                "LSE Pre-Trade Documents": [
                    {
                        "fileName": "XLON-pre-2026-01-05T10_00.csv",
                        "fileKey": "k1%3D",
                        "fileDate": "2026-01-05",
                    },
                    {"fileName": "XLON-pre-2026-01-05T10_01.csv", "fileKey": "k2", "fileDate": "2026-01-05"},
                    {"fileName": "XLON-pre-2026-01-04.csv.gz", "fileKey": "k3", "fileDate": "2026-01-04"},
                ]
            }
        }
    }
}


def fake_site(request: httpx.Request) -> httpx.Response:
    if request.url.path.endswith("/files"):
        return httpx.Response(200, json=CATALOGUE)
    if request.url.path.endswith("/download"):
        key = request.url.params["fileName"]
        return httpx.Response(200, json={"result": {"preSignedUrl": f"https://files.example.com/{key}"}})
    if request.url.host == "files.example.com":
        return httpx.Response(200, content=b"\xef\xbb\xbfh;i\n1;2\n")
    return httpx.Response(404)


def test_the_catalogue_lists_a_feeds_files_newest_first():
    client = Client(httpx.Client(transport=httpx.MockTransport(fake_site)))
    refs = client.files(BY_ID["lse-pre"])
    assert [r.name for r in refs] == [
        "XLON-pre-2026-01-05T10_01.csv",
        "XLON-pre-2026-01-05T10_00.csv",
        "XLON-pre-2026-01-04.csv.gz",
    ]
    assert (refs[0].time, refs[2].time, refs[2].archive) == ("10:01", None, True)
    assert client.files(BY_ID["lse-post"]) == []


def test_a_file_is_fetched_through_its_signed_link_and_read_without_bom():
    client = Client(httpx.Client(transport=httpx.MockTransport(fake_site)))
    ref = FileRef("XLON-pre-2026-01-05T10_00.csv", "k1%3D", "2026-01-05", "10:00")
    content = client.content(ref)
    assert content.startswith(b"\xef\xbb\xbf")  # the bytes as published
    assert text(ref, content) == "h;i\n1;2\n"


def test_an_archive_is_decompressed():
    ref = FileRef("XLON-pre-2026-01-04.csv.gz", "k3", "2026-01-04", None)
    assert text(ref, gzip.compress(b"h;i\n")) == "h;i\n"
