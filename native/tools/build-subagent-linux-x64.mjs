import { existsSync } from "node:fs";
import { join } from "node:path";
import { checkoutCommand, runSubagentAssets } from "./subagent-assets.mjs";

function elfAbi(path) {
  const header = checkoutCommand("readelf", ["-Wh", path]);
  if (!/Class:\s+ELF64/.test(header) || !/Machine:\s+Advanced Micro Devices X86-64/.test(header)) {
    throw new Error(`${path}: expected an ELF64 x86-64 binary`);
  }
  if (/INTERP/.test(checkoutCommand("readelf", ["-Wl", path]))) throw new Error(`${path}: must not depend on a dynamic loader`);
  if (/\(NEEDED\)/.test(checkoutCommand("readelf", ["-Wd", path]))) throw new Error(`${path}: must not have NEEDED libraries`);
  if (/GLIBC_/.test(checkoutCommand("readelf", ["-Ws", path]))) throw new Error(`${path}: must not reference GLIBC symbols`);
  return { format: "elf64-x86-64-static", libc: "musl", dynamicLoader: null, neededLibraries: [], glibcSymbols: false };
}

function configureLinux(environment) {
  const muslGcc = process.env.MUSL_GCC ?? "/usr/bin/musl-gcc";
  if (!existsSync(muslGcc)) throw new Error(`Missing musl linker (${muslGcc})`);
  Object.assign(environment, {
    CC_x86_64_unknown_linux_musl: muslGcc,
    CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER: muslGcc,
  });
  return { linker: muslGcc };
}

runSubagentAssets({
  platform: "linux",
  target: "x86_64-unknown-linux-musl",
  targetDirectory: join(process.env.CARGO_TARGET_DIR ?? ".work/native-subagent-build", "linux-x64"),
  configure: configureLinux,
  inspectAbi: elfAbi,
});
