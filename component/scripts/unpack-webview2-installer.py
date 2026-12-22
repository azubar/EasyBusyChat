"""Unpacks the WebView2 Runtime from Microsoft's standalone installer without running it.

    python scripts/unpack-webview2-installer.py <MicrosoftEdgeStandaloneInstaller*.exe> <empty directory>

The Microsoft Update Catalog offers WebView2 109 only as an installer. Its layers are:
resource D/102 (tar) -> MicrosoftEdge_<arch>_<version>.exe -> resource B7 (7z) ->
MSEDGE.7z -> Chrome-bin/<version>. The 7z layers are read by the tar.exe of Windows 10/11.
The files are written unchanged. Prints the runtime directory; embed-webview2-runtime.ps1
verifies its Authenticode signatures, version and architecture.
"""
import io
import os
import re
import struct
import subprocess
import sys
import tarfile
from pathlib import Path


def pe_resources(data):
    """Yields (type, name, bytes) of every resource of a PE image."""
    pe = struct.unpack_from("<I", data, 60)[0]
    if data[:2] != b"MZ" or data[pe:pe + 4] != b"PE\0\0":
        raise ValueError("not a PE image")
    sections, optional = struct.unpack_from("<H12xH", data, pe + 6)
    magic = struct.unpack_from("<H", data, pe + 24)[0]
    directories = pe + 24 + (112 if magic == 0x20B else 96)
    root_rva = struct.unpack_from("<I", data, directories + 2 * 8)[0]
    table = [struct.unpack_from("<8x4I", data, pe + 24 + optional + 40 * i) for i in range(sections)]

    def offset(rva):
        for virtual_size, address, raw_size, raw in table:
            if address <= rva < address + max(virtual_size, raw_size):
                return raw + rva - address
        raise ValueError("resource address is outside the sections")

    root = offset(root_rva)

    def entries(at):
        named, numbered = struct.unpack_from("<12xHH", data, at)
        for i in range(named + numbered):
            key, child = struct.unpack_from("<II", data, at + 16 + 8 * i)
            if key & 0x80000000:
                start = root + (key & 0x7FFFFFFF)
                length = struct.unpack_from("<H", data, start)[0]
                key = data[start + 2:start + 2 + 2 * length].decode("utf-16-le")
            yield key, root + (child & 0x7FFFFFFF)

    for kind, names in entries(root):
        for name, languages in entries(names):
            for _, leaf in entries(languages):
                rva, size = struct.unpack_from("<II", data, leaf)
                start = offset(rva)
                yield kind, name, data[start:start + size]


def installer_payload(data):
    """The tar with the packages carried by the standalone installer."""
    payload = next((body for kind, name, body in pe_resources(data) if (kind, name) == ("D", 102)), None)
    if payload is None:
        raise ValueError("not a standalone Edge installer: resource D/102 is missing")
    return tarfile.open(fileobj=io.BytesIO(payload), mode="r:")


def extract_7z(archive, directory):
    directory.mkdir()
    tar = Path(os.environ["SystemRoot"], "System32", "tar.exe")
    subprocess.run([str(tar), "-xf", str(archive), "-C", str(directory)], check=True)


def main(installer, output):
    output = Path(output).resolve()
    output.mkdir(parents=True, exist_ok=True)
    if any(output.iterdir()):
        raise ValueError(f"{output} is not empty")
    with installer_payload(Path(installer).read_bytes()) as payload:
        packages = [member for member in payload.getmembers()
                    if re.fullmatch(r"MicrosoftEdge_X(64|86)_[\d.]+\.exe(\.\{[-0-9A-F]+\})?", member.name, re.I)]
        if len(packages) != 1:
            raise ValueError(f"expected one runtime package, found: {payload.getnames()}")
        package = payload.extractfile(packages[0]).read()
    archives = [body for kind, _, body in pe_resources(package) if kind == "B7"]
    if len(archives) != 1:
        raise ValueError("the runtime package has no 7z archive")
    packed = output / "packed.7z"
    packed.write_bytes(archives[0])
    extract_7z(packed, output / "packed")
    inner = list((output / "packed").glob("*.7z"))
    if len(inner) != 1:
        raise ValueError("the runtime package holds no full archive (a differential update?)")
    extract_7z(inner[0], output / "files")
    packed.unlink()
    inner[0].unlink()
    browsers = list((output / "files").rglob("msedgewebview2.exe"))
    if len(browsers) != 1:
        raise ValueError(f"expected one msedgewebview2.exe, found {len(browsers)}")
    print(browsers[0].parent)


if __name__ == "__main__":
    if len(sys.argv) != 3:
        sys.exit(__doc__)
    try:
        main(*sys.argv[1:])
    except (ValueError, OSError, tarfile.TarError, subprocess.CalledProcessError) as error:
        sys.exit(f"Cannot unpack the installer: {error}")
