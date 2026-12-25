"""Which paths skip the sign-in door on an amux Cloud server (caddy-public-links.caddy)."""
import pathlib
import re

RULE = re.search(r"@pub_link path_regexp pub_link (\S+)", (pathlib.Path(__file__).parent / "caddy-public-links.caddy").read_text()).group(1)


def opens(path):
    return re.search(RULE, path) is not None


def test_a_link_and_the_signing_page_are_open():
    link = "/pub/" + "0a" * 16
    for path in (link, link + "/", link + "/x/y.js", "/pub/sign", "/pub/sign/", "/pub/sign/api/open"):
        assert opens(path), path


def test_nothing_else_is():
    for path in ("/", "/pub", "/pub/", "/pub/signs", "/pub/sign-in", "/pub/signatures/", "/PUB/sign/", "/pub/Sign/", "/x/pub/sign/", "/api/signatures",
                 "/pub/" + "0a" * 15, "/pub/" + "0A" * 16 + "/"):
        assert not opens(path), path


if __name__ == "__main__":
    test_a_link_and_the_signing_page_are_open()
    test_nothing_else_is()
    print("2 passed")
