import argparse
import hashlib
import os
from pathlib import Path
import shutil
import subprocess
import tempfile


parser = argparse.ArgumentParser()
parser.add_argument("operation", choices=["create", "sha256"])
parser.add_argument("image", type=Path)
parser.add_argument("--mke2fs", default="mke2fs")
parser.add_argument("--debugfs", default="debugfs")
userspace = parser.add_mutually_exclusive_group()
userspace.add_argument("--init", type=Path)
userspace.add_argument("--busybox", type=Path)
args = parser.parse_args()

if args.operation == "sha256":
    if not args.image.is_file():
        parser.error("disk image must be a regular file")
    digest = hashlib.sha256()
    with args.image.open("rb") as image:
        for chunk in iter(lambda: image.read(1024 * 1024), b""):
            digest.update(chunk)
    print(digest.hexdigest())
else:
    for tool in [args.mke2fs, args.debugfs]:
        if shutil.which(tool) is None:
            parser.error(f"{tool} not found; install e2fsprogs on the image builder")
    if args.init is not None and not args.init.is_file():
        parser.error("init must be a regular file")
    if args.busybox is not None and not args.busybox.is_file():
        parser.error("busybox must be a regular file")
    with args.image.open("xb") as image:
        image.truncate(16 * 1024 * 1024)
    try:
        with tempfile.TemporaryDirectory(prefix="rvsim-storage-") as directory:
            root = Path(directory)
            text = root / "hello.txt"
            text.write_bytes(b"Hello from /dev/vda!\n")
            text.chmod(0o644)
            root.chmod(0o755)
            paths = [text]
            if args.init is not None:
                for name in ["dev", "proc", "sys", "sbin"]:
                    directory = root / name
                    directory.mkdir(mode=0o755)
                    directory.chmod(0o755)
                    paths.append(directory)
                init = root / "sbin/init"
                shutil.copyfile(args.init, init)
                init.chmod(0o755)
                paths.append(init)
            if args.busybox is not None:
                for name in ["bin", "sbin", "dev", "proc", "sys", "etc", "etc/init.d", "root", "tmp", "run"]:
                    directory = root / name
                    directory.mkdir()
                    directory.chmod(0o1777 if name == "tmp" else 0o755)
                    paths.append(directory)
                busybox = root / "bin/busybox"
                shutil.copyfile(args.busybox, busybox)
                busybox.chmod(0o755)
                paths.append(busybox)
                for name in ["sh", "mount", "umount", "ls", "cat", "echo", "printf", "mkdir", "touch", "rm",
                             "grep", "ps", "uname", "dmesg", "sleep", "true", "false", "readlink", "stat",
                             "stty", "blockdev", "head", "wc", "sync", "poweroff"]:
                    link = root / "bin" / name
                    link.symlink_to("busybox")
                    paths.append(link)
                init = root / "sbin/init"
                init.symlink_to("../bin/busybox")
                paths.append(init)
                for source, destination, mode in [("busybox-inittab", "etc/inittab", 0o644),
                                                  ("busybox-rcS", "etc/init.d/rcS", 0o755)]:
                    file = root / destination
                    shutil.copyfile(Path(__file__).parent / source, file)
                    file.chmod(mode)
                    paths.append(file)
                profile = root / "etc/profile"
                profile.write_text("export PATH=/bin:/sbin\nexport HOME=/root\nexport TERM=vt100\nexport PS1='rvsim# '\ncd /root\n")
                profile.chmod(0o644)
                paths.append(profile)
            for path in [*paths, root]:
                os.utime(path, (1700000000, 1700000000), follow_symlinks=False)
            env = {**os.environ, "E2FSPROGS_FAKE_TIME": "1700000000"}
            subprocess.run([
                args.mke2fs, "-q", "-t", "ext4", "-b", "1024", "-I", "256", "-N", "4096",
                "-m", "0", "-U", "7adeb7d0-6ba8-4f5b-83d6-bebd1649986d", "-L", "rvsim-storage",
                "-O", "none,has_journal,extent,filetype,dir_index,sparse_super,large_file,extra_isize,metadata_csum",
                "-E", "root_owner=0:0,hash_seed=7adeb7d0-6ba8-4f5b-83d6-bebd1649986d,lazy_itable_init=0,lazy_journal_init=0",
                "-d", str(root), str(args.image),
            ], check=True, env=env)
            for path in paths:
                guest_path = "/" + path.relative_to(root).as_posix()
                for field, value in [("uid", "0"), ("gid", "0"), ("atime", "1700000000"),
                                     ("mtime", "1700000000"), ("ctime", "1700000000"), ("crtime", "1700000000")]:
                    subprocess.run([args.debugfs, "-w", "-R", f"set_inode_field {guest_path} {field} {value}",
                                    str(args.image)], check=True, env=env)
    except BaseException:
        args.image.unlink()
        raise
