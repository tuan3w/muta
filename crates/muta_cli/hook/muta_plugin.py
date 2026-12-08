"""muta pytest plugin: applies a single mutation to the target module on import.

Activated by the muta runner via `pytest -p muta_plugin` with PYTHONPATH
pointing at this directory and env vars:
  MUTA_ACTIVE=1
  MUTA_TARGET=<relative path of the mutated file>
  MUTA_EDIT=<start>:<end>:<base64 replacement>

The plugin installs a meta-path finder that wraps SourceFileLoader for the
target module so its source bytes get the byte-range edit applied before
compilation. Only the FIRST import of the target is mutated (subsequent
imports use the cached module), which is exactly what we want: the test
suite imports the module once.
"""
import base64
import importlib.machinery
import importlib.util
import os
import sys
# Never cache mutated bytecode: a .pyc written for mutated source would be
# picked up by the next import (same process or next subprocess) via its
# mtime/size match, silently running the wrong code.
sys.dont_write_bytecode = True


def _apply_edit(source: bytes, edit: str) -> bytes:
    start_s, end_s, rep_b64 = edit.split(":", 2)
    start = int(start_s)
    end = int(end_s)
    rep = base64.b64decode(rep_b64)
    return source[:start] + rep + source[end:]


class _MutatingLoader(importlib.machinery.SourceFileLoader):
    def __init__(self, fullname, path, finder=None):
        super().__init__(fullname, path)
        self._finder = finder

    def get_code(self, fullname):
        # Compile from source, never from cached bytecode. SourceFileLoader
        # prefers a .pyc whose recorded mtime/size match the file on disk, and
        # any earlier pytest run leaves exactly that for the UNMUTATED source:
        # the edit in get_data() would then be skipped silently and every
        # mutant would "survive". (Overriding cache_from_source on the loader
        # does not help: the import machinery calls the module-level function.)
        path = self.get_filename(fullname)
        return self.source_to_code(self.get_data(path), path)

    def get_data(self, path):
        data = super().get_data(path)
        if isinstance(data, str):
            data = data.encode("utf-8")
        edit = os.environ.get("MUTA_EDIT", "")
        target = os.environ.get("MUTA_TARGET", "")
        if edit and target and os.path.abspath(path).endswith(target):
            data = _apply_edit(data, edit)
            if self._finder is not None:
                self._finder.applied = True
        return data

    def set_data(self, path, data):
        # Refuse to write bytecode for (possibly mutated) source.
        pass


class _MutatingFinder:
    """Meta-path finder that mutates the target module's source on first import."""

    def __init__(self):
        self._done = False
        # The target module was found and handed our loader.
        self.matched = False
        # The edit was spliced into the source that got compiled.
        self.applied = False

    def status(self):
        """'applied', 'not-loaded' (no test imported the target) or
        'not-applied' (target loaded but the edit never reached the compiler:
        the verdict would be meaningless)."""
        if not self.matched:
            return "not-loaded"
        return "applied" if self.applied else "not-applied"

    def _real_find_spec(self, fullname, path, target):
        """Find spec using only the built-in finders, skipping ourselves."""
        for finder in sys.meta_path:
            if isinstance(finder, _MutatingFinder):
                continue
            try:
                spec = finder.find_spec(fullname, path, target)
            except (ImportError, AttributeError, ValueError):
                continue
            if spec is not None:
                return spec
        return None

    def find_spec(self, fullname, path=None, target=None):
        if self._done:
            return None
        if not os.environ.get("MUTA_ACTIVE"):
            return None
        mtarget = os.environ.get("MUTA_TARGET", "")
        if not mtarget:
            return None
        root = os.environ.get("MUTA_ROOT", os.getcwd())
        mtarget_abs = os.path.abspath(os.path.join(root, mtarget))
        spec = self._real_find_spec(fullname, path, target)
        if spec is None or spec.origin is None:
            return None
        origin = os.path.abspath(spec.origin)
        if origin != mtarget_abs:
            return None
        # Match: build a fresh loader for the same file.
        self._done = True
        self.matched = True
        loader = _MutatingLoader(fullname, spec.origin, self)
        return importlib.util.spec_from_file_location(
            fullname, spec.origin, loader=loader, submodule_search_locations=spec.submodule_search_locations
        )


NOT_LOADED = (
    "muta: mutated module never imported by the tests; mutant not exercised"
)
NOT_APPLIED = (
    "muta: mutation was not applied to the loaded module; verdict unreliable"
)


def pytest_configure(config):
    finder = _MutatingFinder()
    config._muta_finder = finder
    sys.meta_path.insert(0, finder)


def pytest_sessionfinish(session, exitstatus):
    # Legacy one-process-per-mutant path: same guard the worker applies.
    finder = getattr(session.config, "_muta_finder", None)
    if finder is None or not os.environ.get("MUTA_TARGET"):
        return
    status = finder.status()
    if status == "not-loaded":
        print(NOT_LOADED)
    elif status == "not-applied":
        print(NOT_APPLIED)
        if int(exitstatus) == 0:
            session.exitstatus = 2