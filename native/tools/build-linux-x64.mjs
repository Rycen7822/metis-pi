import { checkoutCommand, runHelperAssets } from "./helper-assets.mjs";

if (process.platform !== "linux" || process.arch !== "x64") throw new Error("This builder verifies Linux x64 assets on Linux x64");

function staticAbi(path) {
  const elf = checkoutCommand("readelf", ["-W", "-h", "-l", "-d", "-V", path]);
  if (!/Class:\s+ELF64/.test(elf) || !/Machine:\s+Advanced Micro Devices X86-64/.test(elf)) {
    throw new Error(`${path}: expected x86-64 ELF`);
  }
  if (/\bINTERP\b/.test(elf)) throw new Error(`${path}: dynamic interpreter is not allowed`);
  if (/\(NEEDED\)/.test(elf)) throw new Error(`${path}: shared-library dependency is not allowed`);
  if (/GLIBC_[\d.]+/.test(elf)) throw new Error(`${path}: GLIBC dependency is not allowed`);
  return { machine: "x86-64", interpreter: null, needed: [], glibcVersions: [] };
}

runHelperAssets({
  platform: "linux", target: "x86_64-unknown-linux-musl",
  targetDirectory: process.env.CARGO_TARGET_DIR ?? ".work/native-tools-build",
  cargoOptions: ["--offline"], inspectAbi: staticAbi,
  configure(environment) {
    environment.CC_x86_64_unknown_linux_musl = "musl-gcc";
    environment.CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER = "musl-gcc";
    return { linker: "musl-gcc", linkerVersion: checkoutCommand("musl-gcc", ["--version"]).split("\n")[0] };
  },
});
