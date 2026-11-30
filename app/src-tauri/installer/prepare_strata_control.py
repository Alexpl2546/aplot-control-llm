"""Check the Aplot integration and carry saved configurations into a new Control package."""

import json
import os
from pathlib import Path
import shutil
import stat
import sys


def is_link(path):
    attributes = getattr(path.lstat(), "st_file_attributes", 0)
    return path.is_symlink() or bool(attributes & stat.FILE_ATTRIBUTE_REPARSE_POINT)


def copy_engine(source, destination):
    if destination.exists():
        return
    for folder, directories, files in os.walk(source):
        if any(is_link(Path(folder) / name) for name in directories + files):
            raise ValueError(f"Unexpected link in installed Strata engine: {source.name}")
    staging = destination.with_name("." + destination.name + ".copying")
    if staging.exists():
        if is_link(staging) or staging.resolve().parent != destination.parent.resolve():
            raise ValueError("Unexpected link at the Strata engine staging path")
        shutil.rmtree(staging)
    shutil.copytree(source, staging)
    staging.rename(destination)


def carry_forward(previous, target):
    old = Path(previous)
    if not old.is_dir() or is_link(old) or old.resolve().parent != target.parent:
        return
    marker = old / "aplot-component.json"
    if not marker.is_file() or is_link(marker):
        return
    if json.loads(marker.read_text(encoding="utf-8-sig")).get("id") != "strata":
        return

    # Keep previously installed engines, including the separately managed DeepSeek family.
    for relative, entry in (("components/engine", "engine-component.json"), ("engine-dsv41", "strata-dsv41.exe")):
        source = old / relative
        if not source.is_dir() or source.resolve() != old.resolve() / relative:
            continue
        destination = target / relative
        destination.mkdir(parents=True, exist_ok=True)
        for engine in source.iterdir():
            if engine.is_dir() and not is_link(engine) and (engine / entry).is_file():
                copy_engine(engine, destination / engine.name)

    for config_path in old.glob("strata-*.json"):
        if not config_path.is_file() or is_link(config_path):
            continue
        try:
            config = json.loads(config_path.read_text(encoding="utf-8-sig"))
        except (UnicodeError, json.JSONDecodeError):
            continue
        if not isinstance(config, dict) or not {"exe", "args", "tokenizer", "model_name"} <= config.keys():
            continue
        destination = target / config_path.name
        if destination.exists():
            continue
        # The engine resolves relative model paths against cwd. Python resolves
        # the tokenizer against the installation directory.
        for field, default in (("cwd", "."), ("tokenizer", None)):
            value = config.get(field) or default
            if isinstance(value, str) and not Path(value).is_absolute():
                config[field] = (old / value).resolve().as_posix()
        temporary = destination.with_suffix(".json.copying")
        temporary.write_text(json.dumps(config, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
        temporary.replace(destination)


def main(target, previous=""):
    target = Path(target).resolve()
    sys.path.insert(0, str(target))
    import serve.server
    import setup
    from strata_cli import update_cmd
    from strata_control import engine_component

    if not all(callable(function) for function in (
        serve.server.main, setup.main, engine_component.verify, update_cmd.run,
    )):
        raise ValueError("Strata Control is missing an Aplot runtime entry point")
    if previous:
        carry_forward(previous, target)


if __name__ == "__main__":
    main(*sys.argv[1:])
