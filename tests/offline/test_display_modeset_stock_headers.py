"""Check stock header discovery for the standalone display ABI oracle."""

import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

from tools import oracle_display_modeset as oracle


class StockHeaderTests(unittest.TestCase):
    def test_explicit_headers_and_original_binary_tree(self):
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            for tree in (base / "explicit tree", base / "binary tree"):
                header = tree / "nvidia-drm/nvidia-drm-ioctl.h"
                header.parent.mkdir(parents=True)
                header.touch()
            with patch.object(oracle.rbe, "ORIGINAL", base / "binary tree/nvidia/nv-kernel.o_binary", create=True):
                with patch.dict(os.environ, {}, clear=True):
                    self.assertEqual(oracle.stock_drm_include_root(), base / "binary tree")
                with patch.dict(os.environ, STOCK_NVIDIA_SRC=str(base / "explicit tree")):
                    self.assertEqual(oracle.stock_drm_include_root(), base / "explicit tree")
                with patch.dict(os.environ, STOCK_NVIDIA_SRC=str(base / "missing")):
                    with self.assertRaisesRegex(FileNotFoundError, "STOCK_NVIDIA_SRC"):
                        oracle.stock_drm_include_root()
