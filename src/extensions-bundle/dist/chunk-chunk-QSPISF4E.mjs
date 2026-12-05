import { createRequire as __metisExtRequire } from "node:module"; const require = __metisExtRequire(import.meta.url);
function detachString(text){return text?Buffer.from(text,"utf16le").toString("utf16le"):""}export{detachString};
