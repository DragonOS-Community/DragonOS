import unittest
from unittest.mock import Mock

from sdk_baseline import sample


class CgroupSampleTest(unittest.TestCase):
    def test_namespace_membership(self):
        cases = [
            ("/", "/runtime", "/browser", True),
            ("/container", "/container", "/container/runtime", True),
            ("/container", "/container", "/other", False),
            ("/", "/runtime", "/../browser", False),
            ("/container", "/container/../sibling", "/container", False),
            ("/../container", "/../container", "/../container", False),
        ]
        for root, command, browser, valid in cases:
            with self.subTest(root=root, command=command, browser=browser):
                sandbox = Mock()
                sandbox.commands.run.return_value.stdout = "\n".join(
                    (root, command, "100", "110", "max", "20", browser)
                )
                if valid:
                    self.assertEqual(sample(sandbox, 42)["working_set_bytes"], 80)
                else:
                    with self.assertRaises(ValueError):
                        sample(sandbox, 42)
