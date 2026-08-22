JS_SOURCES := $(wildcard *.js);

data: node_modules $(JS_SOURCES)
	npm exec -- node index.js

node_modules: package.json
	npm install
