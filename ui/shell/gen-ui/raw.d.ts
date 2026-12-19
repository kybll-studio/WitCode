// Vite `?raw` imports used by the Gen UI shell assets. The app tsconfig uses
// `types: []`, so declare the raw module shape locally instead of pulling in
// `vite/client` globals.
declare module "*?raw" {
  const content: string;
  export default content;
}
