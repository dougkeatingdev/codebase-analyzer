// Executed by node -e. Resolve only against source bytes staged by the indexer.
// Never load the analyzed repository's plugins, build scripts or dependencies.
const ts = require(process.argv[1])
const { posix } = require("node:path")
const { files, config } = JSON.parse(require("node:fs").readFileSync(0, "utf8"))
const sources = new Map(files.map(([id, path, text]) => ["/" + path, { id, text }]))
const options = {
  target: ts.ScriptTarget.Latest,
  module: ts.ModuleKind.ESNext,
  moduleResolution: ts.ModuleResolutionKind.Bundler,
  jsx: ts.JsxEmit.Preserve,
  ...ts.convertCompilerOptionsFromJson(ts.parseConfigFileTextToJson("tsconfig.json", config || "{}").config?.compilerOptions || {}, "/").options,
  noLib: true, allowJs: true, noEmit: true, types: [], plugins: []
}
const host = {
  getSourceFile(name, version) {
    const input = sources.get(posix.normalize(name))
    if (input) return ts.createSourceFile(name, input.text, version, true)
  },
  getDefaultLibFileName: () => "/lib.d.ts",
  getCurrentDirectory: () => "/",
  getCanonicalFileName: name => name,
  getNewLine: () => "\n",
  useCaseSensitiveFileNames: () => true,
  fileExists: path => sources.has(posix.normalize(path)),
  readFile: path => sources.get(posix.normalize(path))?.text,
  writeFile() {}
}
const program = ts.createProgram([...sources.keys()], options, host)
const checker = program.getTypeChecker()
const results = []
// TypeScript uses UTF-16 offsets, Tree-sitter uses UTF-8. Cache offset maps per file.
function byte(file, node) {
  if (!file.bytes) {
    file.bytes = new Uint32Array(file.text.length + 1)
    let i = 0, offset = 0
    for (const char of file.text) {
      i += char.length
      offset += Buffer.byteLength(char)
      file.bytes[i] = offset
    }
  }
  return file.bytes[node.getStart()]
}
for (const sf of program.getSourceFiles()) {
  const from = sources.get(sf.fileName)
  if (!from) continue
  function visit(node) {
    if (ts.isCallExpression(node) || ts.isNewExpression(node)) {
      const expr = node.expression
      let symbol = checker.getSymbolAtLocation(ts.isPropertyAccessExpression(expr) ? expr.name : expr)
      if (symbol && symbol.flags & ts.SymbolFlags.Alias) symbol = checker.getAliasedSymbol(symbol)
      const decl = symbol?.valueDeclaration || symbol?.declarations?.[0]
      const to = decl && sources.get(decl.getSourceFile().fileName)
      const binding = to && decl.name ? [to.id, byte(to, decl.name)] : null
      results.push([from.id, byte(from, expr), binding])
    }
    ts.forEachChild(node, visit)
  }
  visit(sf)
}
process.stdout.write(JSON.stringify(results))
