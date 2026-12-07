function unbundled(): never {
  throw new Error("shiki regex engines are not bundled: render with the highlights backend");
}

export const createOnigurumaEngine = unbundled;
export const createJavaScriptRegexEngine = unbundled;
export default unbundled;
