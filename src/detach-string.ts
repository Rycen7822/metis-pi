/** Detach a substring from any large V8 SlicedString/ConsString backing store. */
export function detachString(text: string): string {
  return text ? Buffer.from(text, "utf16le").toString("utf16le") : "";
}
