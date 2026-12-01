#!/bin/bash
# Minimal stdio MCP server: answers initialize and tools/list with two tools.
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"initialize"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"fake","version":"1"}}}\n' "$id" ;;
    *'"tools/list"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"a","description":"first tool","inputSchema":{"type":"object"}},{"name":"b","description":"second tool","inputSchema":{"type":"object"}}]}}\n' "$id" ;;
  esac
done
