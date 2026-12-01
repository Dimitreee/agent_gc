# Agent GC docs site

Source of https://dimitreee.github.io/agent_gc/ (Astro + Starlight).

```sh
nvm use            # Node from .nvmrc
npm ci
npm run dev        # http://localhost:4321/agent_gc/
npm run build && npm run check
```

Pages live in `src/content/docs/`. Internal links must start with `/agent_gc/`.
