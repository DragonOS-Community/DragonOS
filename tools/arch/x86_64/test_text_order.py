import unittest
from unittest.mock import mock_open, patch, Mock

if __package__:
    from . import text_order
else:
    import text_order


class TextOrderTests(unittest.TestCase):
    @patch.object(text_order.subprocess, "check_output")
    def test_llvm_suffix(self, nm):
        elf = Mock()
        elf.open = mock_open(
            read_data=b"\x7fELF\x02\x01" + bytes(10) + b"\x02\x00\x3e\x00"
        )
        nm.return_value = """0 R _default_kernel_load_base
10 4 t _Ra.llvm.123
20 4 t _Ra.llvm.*
30 4 t _Ra.llvm.1.llvm.2
40 4 t _Ra.llvm.name
"""
        self.assertEqual(text_order.symbols(elf), {16: [("_Ra.llvm.123", 4)]})

    @patch.object(text_order.subprocess, "check_output")
    def test_target_kind(self, nm):
        elf = Mock()
        elf.open = mock_open(
            read_data=b"\x7fELF\x02\x01" + bytes(10) + b"\x02\x00\x3e\x00"
        )
        native = "0 R _default_kernel_load_base\n"
        entry = "0 T pvm_pvh_entry\n"
        pvm = entry + "0 a pvm_link_bias\n"
        for markers in (native, entry, pvm, native + pvm):
            nm.return_value = markers + "10 4 t _Ra"
            for mode in (True, False):
                if markers == (pvm if mode else native):
                    self.assertIn(16, text_order.symbols(elf, pvm=mode))
                else:
                    with self.assertRaises(ValueError):
                        text_order.symbols(elf, pvm=mode)

    def test_pvm_layout(self):
        script = (text_order.SCRIPT.parent / "pvm/link.lds").read_text()
        output = text_order.render(script, ["_Ra"], pvm=True)
        selector = "*(.text._Ra .text.unlikely._Ra .text.hot._Ra .ltext._Ra .ltext.unlikely._Ra .ltext.hot._Ra)"
        self.assertLess(output.index("__text_no_patch_end"), output.index(selector))
        self.assertLess(
            output.index(selector), output.index("*(.text .text.* .ltext .ltext.*)")
        )
        self.assertEqual(output.replace(selector + "\n\t\t", ""), script)
        with self.assertRaises(ValueError):
            text_order.render(script, ["_Ra"])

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
