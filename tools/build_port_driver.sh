#!/usr/bin/env bash
# build_port_driver.sh -- the virtual COM port driver (windows/port-driver: UMDF 2, x64) from WSL, into
# target/port-driver/: symbioticport.dll, symbioticport.inf and its licence. Not signed: each machine signs its own copy when it
# is installed (windows/port-driver.ps1).
# The framework's headers and its entry library come from the released WDK 10.0.19041, whose licence lets a program built
# with them be given away (the WDK packages on NuGet are under pre-release terms). Fetched once into target/wdf, never in git.
# The DLL must come out the same for the same source, so that an upgrade can tell that it has nothing to install. `version` is
# what the DLL says of itself, raised with every change of the driver; the package gets a version of its own when it is signed.
set -euo pipefail
cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$PATH"
version=1.0.0.0
date=12/19/2026

kit=target/wdf
inc=$kit/include; lib=$kit/WdfDriverStubUm.lib
if [ ! -s "$lib" ] || [ ! -s "$inc/wdf.h" ]; then
    rm -rf "$kit"; mkdir -p "$kit/in"
    base=https://download.microsoft.com/download/c/f/8/cf80b955-d578-4635-825c-2801911f9d79/wdk/Installers
    curl -fsSL -o "$kit/in/wdf.msi" "$base/Windows%20Driver%20Framework%20Headers%20and%20Libs-x86_en-us.msi"
    for c in 37adab5deec3e494181513d584507037 3ce55adfa0b6876d81201bf8bfc22de5 70cb709a75682a70f678a2bf60cf10ce; do
        curl -fsSL -o "$kit/in/$c.cab" "$base/$c.cab"
    done
    (cd "$kit/in" && sha256sum --quiet -c <<'SUMS'
29ef338dfc480c60efd9bdeb02316fb6fae37ce1127727f1ae54d8a0539056e4  wdf.msi
cb43e4b1db8994cc4193ea5a79f646dc1d27dc6b64e58067449af20ac49a45ad  37adab5deec3e494181513d584507037.cab
d594479f79e08e6756b072b33936c4883dd5abc26c9a3b1bb04c99c6a785e132  3ce55adfa0b6876d81201bf8bfc22de5.cab
52f9e270435e31e6f5e114674c64f2246a262693782d86aef5855cd0b6b2904c  70cb709a75682a70f678a2bf60cf10ce.cab
SUMS
    msiextract -C ../out wdf.msi >/dev/null)
    umdf="$kit/out/Program Files/Windows Kits/10"
    cp -r "$umdf/Include/wdf/umdf/2.25" "$inc"
    cp "$umdf/Lib/wdf/umdf/x64/2.25/WdfDriverStubUm.lib" "$lib"
    rm -rf "$kit/in" "$kit/out"
fi
xwin=$HOME/.cache/cargo-xwin/xwin
[ -d "$xwin/sdk/include/um" ] || { echo "no Windows SDK in $xwin: run a cargo xwin build first"; exit 1; }
link=$(find "$(rustc --print sysroot)" -name rust-lld | head -1)
[ -n "$link" ] || { echo "no rust-lld in $(rustc --print sysroot)"; exit 1; }

src=windows/port-driver; out=target/port-driver; obj=$out/obj
rm -rf "$out"; mkdir -p "$obj"
# The headers name each other in another case than the files have.
python3 - "$PWD/$inc" > "$obj/case.yaml" <<'PY'
import json, os, sys
d = sys.argv[1]
files = [{"type": "file", "name": f, "external-contents": os.path.join(d, f)} for f in sorted(os.listdir(d))]
print(json.dumps({"version": 0, "case-sensitive": "false", "roots": [{"type": "directory", "name": d, "contents": files}]}))
PY
for f in "$src"/*.c; do
    clang-cl --target=x86_64-pc-windows-msvc /nologo /c /O2 /MT /W3 /WX /GS /guard:cf /Brepro \
        -Xclang -ivfsoverlay -Xclang "$PWD/$obj/case.yaml" \
        /DUMDF_VERSION_MAJOR=2 /DUMDF_VERSION_MINOR=25 /D_WIN32_WINNT=0x0A00 /DWINVER=0x0A00 /DNTDDI_VERSION=0x0A000006 \
        /DWINNT=1 /DWIN32_LEAN_AND_MEAN=1 /D_WIN64 /D_AMD64_ /DAMD64 /DUNICODE /D_UNICODE \
        -imsvc "$xwin/crt/include" -imsvc "$xwin/sdk/include/ucrt" -imsvc "$xwin/sdk/include/um" -imsvc "$xwin/sdk/include/shared" \
        -imsvc "$PWD/$inc" "/Fo$obj/$(basename "$f" .c).obj" "$f"
done
cat > "$obj/version.rc" <<RC
1 VERSIONINFO
FILEVERSION ${version//./,}
PRODUCTVERSION ${version//./,}
FILEFLAGSMASK 0x3F
FILEOS 0x4
FILETYPE 0x2
BEGIN
    BLOCK "StringFileInfo"
    BEGIN
        BLOCK "040904B0"
        BEGIN
            VALUE "CompanyName", "Viper488"
            VALUE "FileDescription", "Symbiotic virtual COM port driver"
            VALUE "FileVersion", "$version"
            VALUE "InternalName", "symbioticport"
            VALUE "LegalCopyright", "Copyright (c) 2026 VCNS Tech Ltd, Microsoft Corporation; changed for Viper488 Symbiotic VISA. MS-PL."
            VALUE "OriginalFilename", "symbioticport.dll"
            VALUE "ProductName", "Viper488 Symbiotic VISA"
            VALUE "ProductVersion", "$version"
        END
    END
    BLOCK "VarFileInfo"
    BEGIN
        VALUE "Translation", 0x0409, 1200
    END
END
RC
# The C runtime's start-up is linked in and the rest is Windows' own ucrtbase.dll: the SDK's static libucrt.lib names none of the
# functions it calls through pointers, so lld leaves them out of the control-flow guard's table and the DLL is ended as it loads.
llvm-rc /FO "$obj/version.res" "$obj/version.rc"
"$link" -flavor link /nologo /dll "/out:$out/symbioticport.dll" /Brepro /guard:cf /dynamicbase /highentropyva /nxcompat /opt:ref /noimplib \
    "$obj"/*.obj "$obj/version.res" "$lib" "/libpath:$xwin/crt/lib/x86_64" "/libpath:$xwin/sdk/lib/um/x86_64" "/libpath:$xwin/sdk/lib/ucrt/x86_64" \
    /nodefaultlib:libucrt.lib ucrt.lib ntdll.lib mincore.lib
sed -e "s/@VERSION@/$version/" -e "s,@DATE@,$date," "$src/symbioticport.inx" | sed 's/$/\r/' > "$out/symbioticport.inf"
! grep -q '@' "$out/symbioticport.inf" || { echo "symbioticport.inf has an @ left"; exit 1; }
cp "$src/LICENSE.txt" "$src/NOTICE.txt" "$out/"
rm -rf "$obj"
echo "$out"
