import { createRequire as __metisExtRequire } from "node:module"; const require = __metisExtRequire(import.meta.url);
import{sdkVersion}from"./chunk-chunk-B2FKHSBH.mjs";import{SessionManager,VERSION}from"./chunk-chunk-IECVS6HY.mjs";function hasMetisHostSDK(){return VERSION===sdkVersion&&typeof SessionManager.prototype.getBranchMetadata=="function"}export{hasMetisHostSDK};
