import gzip
import traceback

import httpx
import pytest

from markets_core.dmd import Client, DownloadError, FileRef, files, text
from markets_core.feeds import BY_ID

API = "https://dmd.example.com/api/web"  # collector.dmd_url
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
    catalogue = Client(httpx.Client(transport=httpx.MockTransport(fake_site)), API).catalogue()
    refs = files(catalogue, BY_ID["lse-pre"])
    assert [r.name for r in refs] == [
        "XLON-pre-2026-01-05T10_01.csv",
        "XLON-pre-2026-01-05T10_00.csv",
        "XLON-pre-2026-01-04.csv.gz",
    ]
    assert (refs[0].time, refs[2].time, refs[2].archive) == ("10:01", None, True)
    assert files(catalogue, BY_ID["lse-post"]) == []


def test_the_catalogue_is_asked_again_on_every_round():
    asked = []

    def site(request: httpx.Request) -> httpx.Response:
        asked.append(str(request.url))
        return fake_site(request)

    client = Client(httpx.Client(transport=httpx.MockTransport(site)), API)
    client.catalogue()
    client.catalogue()
    assert asked == [f"{API}/files", f"{API}/files"]


def test_a_file_is_fetched_through_its_signed_link_and_read_without_bom():
    client = Client(httpx.Client(transport=httpx.MockTransport(fake_site)), API)
    ref = FileRef("XLON-pre-2026-01-05T10_00.csv", "k1%3D", "2026-01-05", "10:00")
    content = client.content(ref)
    assert content.startswith(b"\xef\xbb\xbf")  # the bytes as published
    assert text(ref, content) == "h;i\n1;2\n"


def test_an_archive_is_decompressed():
    ref = FileRef("XLON-pre-2026-01-04.csv.gz", "k3", "2026-01-04", None)
    assert text(ref, gzip.compress(b"h;i\n")) == "h;i\n"


def site_answering(download: httpx.Response):
    def answer(request: httpx.Request) -> httpx.Response:
        if request.url.path.endswith("/download"):
            signed = "https://files.example.com/k1?X-Amz-Signature=s3cr3t-signature&X-Amz-Expires=60"
            return httpx.Response(200, json={"result": {"preSignedUrl": signed}})
        return download

    return Client(httpx.Client(transport=httpx.MockTransport(answer)), API)


REF = FileRef("XLON-pre-2026-01-05T10_00.csv", "k1", "2026-01-05", "10:00")


@pytest.mark.parametrize(
    "download, reason",
    [
        (httpx.Response(200, content=b""), "empty"),
        (httpx.Response(200, headers={"Content-Length": "100"}, content=b"h;i\n1;2\n"), "of 100"),
    ],
)
def test_an_empty_or_short_download_is_refused(download, reason):
    with pytest.raises(DownloadError, match=reason):
        site_answering(download).content(REF)


def test_a_failed_download_never_shows_the_signed_link():
    with pytest.raises(DownloadError) as caught:
        site_answering(httpx.Response(503)).content(REF)
    shown = "".join(traceback.format_exception(caught.value))
    assert "503" in shown and "files.example.com/k1" in shown
    assert "s3cr3t" not in shown and "X-Amz" not in shown
