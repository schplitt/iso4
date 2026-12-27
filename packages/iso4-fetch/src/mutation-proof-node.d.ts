declare module 'node:process' {
  const process: { stderr: { write: (text: string) => boolean } }
  export default process
}
