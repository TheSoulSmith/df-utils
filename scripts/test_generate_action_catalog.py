import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

from generate_action_catalog import ident, variant_ident


class SymbolicNameTests(unittest.TestCase):
    def test_operator_names_map_to_stable_identifiers(self):
        self.assertEqual(ident("/"), "Div")
        self.assertEqual(ident("%"), "Mod")
        self.assertEqual(variant_ident("<=", set()), "LessThanOrEqual")

    def test_generator_rejects_unrecognized_symbolic_name(self):
        dump = {
            "codeblocks": [{"name": "Test", "identifier": "test"}],
            "actions": [
                {
                    "codeblockName": "Test",
                    "name": "?",
                    "icon": {"arguments": []},
                }
            ],
        }
        generator = Path(__file__).with_name("generate_action_catalog.py")
        with tempfile.TemporaryDirectory() as temp_dir:
            source = Path(temp_dir) / "actiondump.json"
            source.write_text(json.dumps(dump))
            result = subprocess.run(
                [
                    sys.executable,
                    str(generator),
                    str(source),
                    str(Path(temp_dir) / "catalog.rs"),
                ],
                capture_output=True,
                text=True,
                check=False,
            )

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("unrecognized invalid name '?'", result.stderr)


if __name__ == "__main__":
    unittest.main()
