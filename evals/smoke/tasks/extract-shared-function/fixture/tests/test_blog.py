import unittest

from blog.posts import post_url
from blog.tags import tag_url


class UrlTest(unittest.TestCase):
    def test_post_url(self):
        self.assertEqual(post_url("Hello, World!"), "/posts/hello-world")

    def test_tag_url(self):
        self.assertEqual(tag_url("  Rust & WebAssembly  "), "/tags/rust-webassembly")


if __name__ == "__main__":
    unittest.main()
