"""Invoked with Python isolated mode, only inside the same jail as Shell."""
import json
import os
import secrets
import stat
import sys

DIR = os.O_DIRECTORY | os.O_NOFOLLOW | os.O_RDONLY


def read_regular(parent, name, limit):
    fd = os.open(name, os.O_RDONLY | os.O_NONBLOCK | os.O_NOFOLLOW, dir_fd=parent)
    with os.fdopen(fd, "rb") as source:
        metadata = os.fstat(source.fileno())
        if not stat.S_ISREG(metadata.st_mode):
            raise ValueError("path must be a regular file")
        raw = source.read(limit + 1)
    if len(raw) > limit:
        raise ValueError("file exceeds 1 MiB")
    return raw.decode("utf-8"), metadata


def write_atomic(parent, name, data, previous):
    temporary = ".tapestry-" + secrets.token_hex(16)
    fd = os.open(temporary, os.O_EXCL | os.O_CREAT | os.O_WRONLY, 0o600, dir_fd=parent)
    try:
        with os.fdopen(fd, "wb") as output:
            if previous is not None:
                os.fchmod(output.fileno(), previous.st_mode & 0o777)
            output.write(data)
        current = lstat(parent, name)
        if identity(current) != identity(previous):
            raise ValueError("target changed during operation")
        if previous is None:
            os.link(temporary, name, src_dir_fd=parent, dst_dir_fd=parent)
        else:
            os.replace(temporary, name, src_dir_fd=parent, dst_dir_fd=parent)
    finally:
        try:
            os.unlink(temporary, dir_fd=parent)
        except FileNotFoundError:
            pass


def lstat(parent, name):
    try:
        result = os.stat(name, dir_fd=parent, follow_symlinks=False)
    except FileNotFoundError:
        return None
    if not stat.S_ISREG(result.st_mode):
        raise ValueError("path must be a regular file, not a symlink")
    return result


def identity(info):
    return None if info is None else (
        info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns, info.st_ctime_ns
    )


def main(req):
    parts, limit = req["parts"], req["limit"]
    fd = os.open(req["root"], DIR)
    try:
        for part in parts[:-1]:
            child = os.open(part, DIR, dir_fd=fd)
            os.close(fd)
            fd = child
        name = parts[-1]
        if req["action"] == "read":
            raw, _ = read_regular(fd, name, limit)
            sys.stdout.buffer.write(raw.encode("utf-8"))
            return
        if req["action"] == "edit":
            text, previous = read_regular(fd, name, limit)
            old = req["old_text"]
            first = text.find(old)
            if first == -1 or text.find(old, first + 1) != -1:
                raise ValueError("old_text must appear exactly once")
            new = text[:first] + req["new_text"] + text[first + len(old):]
        else:
            previous = lstat(fd, name)
            new = req["content"]
        encoded = new.encode("utf-8")
        if len(encoded) > limit:
            raise ValueError("result exceeds 1 MiB")
        write_atomic(fd, name, encoded, previous)
        print("ok")
    finally:
        os.close(fd)


try:
    main(json.load(sys.stdin))
except (OSError, ValueError) as error:
    print(str(error), file=sys.stderr)
    sys.exit(1)
