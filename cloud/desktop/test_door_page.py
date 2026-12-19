#!/usr/bin/env python3
"""The sign-in page: the server's own name, line, color and logo, and nothing a visitor can inject.

    python3 cloud/desktop/test_door_page.py
"""
import os
import sys
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import door  # noqa: E402


class Page(unittest.TestCase):
    def brand(self, **v):
        door._brand.update(at=9e18, v=v)
        return door.brand_fields("Sign in to %s", "%s", "")

    def page(self, f, **over):
        return door.PAGE % {"host": "h", "next": "/", "user": "", "note": "", "lock": "", "code": "", "focus": "", "err": "", **f, **over}

    def test_it_wears_the_servers_brand(self):
        b = self.page(self.brand(name="Acme Property", tagline="Property operations", color="#b93f2c", logo_url="/api/branding/logo.png"))
        for want in ("<title>Sign in to Acme Property</title>", "<h1>Acme Property</h1>", "Property operations", "--c:#b93f2c;--on:#fff", 'src="/_door/logo"'):
            self.assertIn(want, b)

    def test_it_stands_without_a_brand_and_escapes_one(self):
        b = self.page(self.brand())
        self.assertIn("<h1>amux</h1>", b)
        self.assertNotIn("/_door/logo", b)
        b = self.page(self.brand(name="<script>x</script>", color="red;}body{display:none", logo_url="https://evil.example/x.png"))
        self.assertNotIn("<script>x", b)
        self.assertNotIn("display:none", b)
        self.assertNotIn("evil.example", b)

    def test_no_logo_asks_amux_for_nothing(self):
        self.brand()
        sent, was = [], door.urllib.request.urlopen
        door.urllib.request.urlopen = lambda *a, **k: self.fail("fetched amux's front page as a logo")
        try:
            door.Door.logo(type("H", (), {"send": lambda s, *a: sent.append(a[0])})())
        finally:
            door.urllib.request.urlopen = was
        self.assertEqual(sent, [404])

    def test_text_on_the_button_is_readable(self):
        self.assertEqual(self.brand(color="#f5d76e")["on"], "#1b1f23")
        self.assertEqual(self.brand(color="#123456")["on"], "#fff")

    def test_both_pages_keep_their_fields(self):
        f = self.brand()
        for n in ("username", "password", "next"):
            self.assertIn('name="%s"' % n, self.page(f))
        j = door.JOIN_PAGE % {"host": "h", "next": "t", "user": "", "err": "", **f}
        for n in ("username", "password", "password2", "invite"):
            self.assertIn('name="%s"' % n, j)
        self.assertIn('action="/_door/join"', j)


if __name__ == "__main__":
    unittest.main()
