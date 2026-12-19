class CustomParser {
  invoke(input, opts) {
    return { input, opts };
  }
}
const p = new CustomParser();
p.invoke("expr", { recursionLimit: 500 });
