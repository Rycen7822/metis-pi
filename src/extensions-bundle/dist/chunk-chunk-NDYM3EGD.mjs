import { createRequire as __metisExtRequire } from "node:module"; const require = __metisExtRequire(import.meta.url);
function commandChoices(source){return input=>{let prefix=input.trimStart();return(typeof source=="function"?source(prefix):source).filter(value=>value.startsWith(prefix)).map(value=>({value,label:value}))}}export{commandChoices};
