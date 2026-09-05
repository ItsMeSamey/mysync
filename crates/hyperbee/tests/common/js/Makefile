JS_SOURCES := $(wildcard *.js)
JS_RUNTIME := $(shell if [ -n "$$HYPERBEE_NODE" ]; then printf '%s' "$$HYPERBEE_NODE"; elif [ -x "$$HOME/.local/bin/node-real" ]; then printf '%s' "$$HOME/.local/bin/node-real"; elif node -p "process.release?.name === 'node' && !process.versions.bun ? 'node' : ''" 2>/dev/null | grep -qx node; then printf '%s' node; else printf '%s' node; fi)
JS_INSTALL := $(shell command -v npm >/dev/null 2>&1 && echo "npm install" || echo "bun install --no-save --offline")

data: node_modules $(JS_SOURCES)
	$(JS_RUNTIME) index.js

node_modules: package.json package-lock.json
	$(JS_INSTALL)
