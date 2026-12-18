import unittest
from unittest.mock import patch

if __package__:
    from . import text_order
else:
    import text_order


class TextOrderTests(unittest.TestCase):
    def test_first_use_with_aliases_and_gaps(self):
        table = {16: [("_Ra", 4), ("_Rb", 2)], 32: [("_Rc", 1)]}
        self.assertEqual(text_order.sampled_names(table, ["f", "14", "1f", "21"]), [])
        self.assertEqual(
            text_order.sampled_names(table, ["0x20", "13", "11", "20"]),
            ["_Rc", "_Ra", "_Rb"],
        )
        with self.assertRaises(ValueError):
            text_order.sampled_names(table, ["invalid"])

    @patch.object(
        text_order, "demangle", side_effect=lambda names: [s[:3] for s in names]
    )
    def test_match_across_builds(self, _):
        target = {16: [("_Ra1", 4)], 32: [("_Rb2", 2), ("_Rc3", 2)]}
        order = text_order.match(["_Rb0", "_Ra0", "_Rb4"], target)
        self.assertEqual(order, ["_Rb2", "_Rc3", "_Ra1"])

    def test_preserve_fallback(self):
        script = "KEEP(*(.text.no_patch))\n*(.text.*)"
        result = text_order.render(script, ["_Ra", "_Rb"])
        self.assertEqual(
            result.split(),
            [
                "KEEP(*(.text.no_patch))",
                "*(.text._Ra",
                ".text.unlikely._Ra",
                ".text.hot._Ra)",
                "*(.text._Rb",
                ".text.unlikely._Rb",
                ".text.hot._Rb)",
                "*(.text.*)",
            ],
        )
        for bad in ["", script * 2]:
            with self.assertRaises(ValueError):
                text_order.render(bad, ["_Ra"])
        with self.assertRaises(ValueError):
            text_order.render(script, [])


if __name__ == "__main__":
    unittest.main()
