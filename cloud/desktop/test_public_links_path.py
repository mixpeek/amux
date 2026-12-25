"""Which paths skip the sign-in door on an amux Cloud server (caddy-public-links.caddy)."""
import pathlib
import re
import urllib.parse

SNIPPET = (pathlib.Path(__file__).parent / "caddy-public-links.caddy").read_text()
RULE = re.search(r"path_regexp pub_link (\S+)", SNIPPET).group(1)
SENT = re.search(r'expression \{http\.request\.uri\}\.startsWith\("([^"]+)"\)', SNIPPET).group(1)


def opens(path):
    """As Caddy decides: the regexp sees the decoded path, the expression the address as sent."""
    return re.search(RULE, urllib.parse.unquote(path)) is not None and path.startswith(SENT)


def test_a_link_and_the_signing_page_are_open():
    link = "/pub/" + "0a" * 16
    for path in (link, link + "/", link + "/x/y.js", "/pub/sign", "/pub/sign/", "/pub/sign/api/open"):
        assert opens(path), path


def test_nothing_else_is():
    for path in ("/", "/pub", "/pub/", "/pub/signs", "/pub/sign-in", "/pub/signatures/", "/PUB/sign/", "/pub/Sign/", "/x/pub/sign/", "/api/signatures", "/%70ub/sign", "/%70ub/" + "0a" * 16 + "/",
                 "/pub/" + "0a" * 15, "/pub/" + "0A" * 16 + "/"):
        assert not opens(path), path


if __name__ == "__main__":
    test_a_link_and_the_signing_page_are_open()
    test_nothing_else_is()
    print("2 passed")
