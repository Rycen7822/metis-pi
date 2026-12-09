import { join } from "node:path";
import { checkoutCommand, runAddonAssets } from "./addon-assets.mjs";

const GLIBC_MAX = [2, 39];

function elfAddonAbi(path) {
  const header = checkoutCommand("readelf", ["-Wh", path]);
  if (!/Class:\s+ELF64/.test(header) || !/Machine:\s+Advanced Micro Devices X86-64/.test(header) || !/Type:\s+DYN/.test(header)) {
    throw new Error(`${path}: expected an ELF64 x86-64 shared object`);
  }
  const dynamic = checkoutCommand("readelf", ["-Wd", path]);
  if (/\((RPATH|RUNPATH)\)/.test(dynamic)) {
    throw new Error(`${path}: unexpected RPATH/RUNPATH in native addon`);
  }
  const versions = [...checkoutCommand("readelf", ["-WV", path]).matchAll(/\bGLIBC_(\d+)\.(\d+)\b/g)];
  const [maxMajor, maxMinor] = GLIBC_MAX;
  const maxSeen = versions.reduce((best, [, maj, min]) => {
    const a = Number(maj);
    const b = Number(min);
    if (a > maxMajor || (a === maxMajor && b > maxMinor)) {
      throw new Error(`${path}: exceeds GLIBC_${maxMajor}.${maxMinor} baseline (found GLIBC_${a}.${b})`);
    }
    return a > best[0] || (a === best[0] && b > best[1]) ? [a, b] : best;
  }, [0, 0]);
  const mod = { exports: {} };
  process.dlopen(mod, path);
  if (
    typeof mod.exports.parseBashPlainCommands !== "function"
    || typeof mod.exports.jsonEscapedLength !== "function"
    || typeof mod.exports.sessionStoreOpen !== "function"
  ) {
    throw new Error(`${path}: missing expected N-API exports`);
  }
  return { format: "elf64-x86-64-cdylib", maxGlibc: `${maxSeen[0]}.${maxSeen[1]}`, napiVersion: 8 };
}

runAddonAssets({
  platform: "linux",
  target: "x86_64-unknown-linux-gnu",
  rustFlags: ["-C", "target-cpu=x86-64", "-C", "link-arg=-Wl,--allow-shlib-undefined"],
  targetDirectory: join(process.env.CARGO_TARGET_DIR ?? ".work/native-addon-build", "linux-x64"),
  artifactName: "libmetis_helper.so",
  inspectAbi: elfAddonAbi,
});
