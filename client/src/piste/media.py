"""Media values for ``run.log``: videos and images uploaded to the server."""

from __future__ import annotations

import os
import shutil
import tempfile
from typing import Any, ClassVar

VIDEO_EXTS = frozenset({".mp4", ".webm", ".mov", ".m4v"})
IMAGE_EXTS = frozenset({".png", ".jpg", ".jpeg", ".gif", ".webp"})


class Media:
    """A file to upload. The file is copied when logged, so the original can
    be overwritten or deleted straight away."""

    exts: ClassVar[frozenset[str]] = frozenset()

    def __init__(self, path: Any, caption: str | None = None):
        self.path = os.fspath(path)
        self.caption = caption
        ext = os.path.splitext(self.path)[1].lower()
        if ext not in self.exts:
            raise ValueError(
                f"{type(self).__name__} needs one of {sorted(self.exts)}, got {self.path!r}"
            )
        if not os.path.isfile(self.path):
            raise FileNotFoundError(self.path)

    def _snapshot(self, tmpdir: str) -> str:
        """Copy the file into ``tmpdir`` and return the copy's path."""
        fd, dst = tempfile.mkstemp(dir=tmpdir, suffix="_" + os.path.basename(self.path))
        os.close(fd)
        shutil.copyfile(self.path, dst)
        return dst


class Video(Media):
    """A video file (mp4, webm, mov)."""

    exts = VIDEO_EXTS


class Image(Media):
    """An image: a file path, a PIL image, or an HxW / HxWx3 / HxWx4 numpy array.

    Float arrays are taken to be in [0, 1]. PIL images and arrays need pillow.
    """

    exts = IMAGE_EXTS

    def __init__(self, data: Any, caption: str | None = None):
        self._owned: str | None = None
        if not isinstance(data, (str, os.PathLike)):
            data = self._owned = _save_png(data)
        super().__init__(data, caption)

    def _snapshot(self, tmpdir: str) -> str:
        if self._owned is None:
            return super()._snapshot(tmpdir)
        # Already a private temp file: hand it over instead of copying.
        dst = os.path.join(tmpdir, os.path.basename(self._owned))
        shutil.move(self._owned, dst)
        self._owned = None
        return dst


def _save_png(obj: Any) -> str:
    try:
        from PIL import Image as PILImage
    except ImportError as e:
        raise ImportError(
            "logging an image that is not a file path needs pillow: pip install pillow"
        ) from e
    if not isinstance(obj, PILImage.Image):
        import numpy as np

        if hasattr(obj, "detach"):  # torch tensor
            obj = obj.detach().cpu().numpy()
        arr = np.asarray(obj)
        if arr.dtype != np.uint8:
            arr = (
                (np.clip(arr.astype("float32"), 0.0, 1.0) * 255).round().astype("uint8")
            )
        if (
            arr.ndim == 3
            and arr.shape[0] in (1, 3, 4)
            and arr.shape[2] not in (1, 3, 4)
        ):
            arr = arr.transpose(1, 2, 0)  # CHW -> HWC
        if arr.ndim == 3 and arr.shape[2] == 1:
            arr = arr[:, :, 0]
        obj = PILImage.fromarray(arr)
    fd, path = tempfile.mkstemp(suffix=".png", prefix="image_")
    os.close(fd)
    obj.save(path, format="PNG")
    return path
