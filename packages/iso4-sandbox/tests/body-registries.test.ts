/**
 * The list of a run's streamed bodies that the host sends, on its own: which
 * body is cancelled when the run is over, and how often.
 */
import { describe, expect, onTestFinished, test, vi } from 'vitest'
import { StreamSourceRegistry, materializeHostTypes } from '../src/web-codec.js'

function body(): { reader: ReadableStreamDefaultReader<Uint8Array>, cancel: ReturnType<typeof vi.spyOn> } {
  const reader = new ReadableStream<Uint8Array>().getReader()
  return { reader, cancel: vi.spyOn(reader, 'cancel') }
}

describe('bodies the host sends', () => {
  test('one still being read ahead is cancelled once, however often the run is released', () => {
    const streams = new StreamSourceRegistry()
    const { reader, cancel } = body()
    streams.beginProbe(reader)
    expect(cancel).not.toHaveBeenCalled()
    streams.releaseAll()
    streams.releaseAll()
    expect(cancel).toHaveBeenCalledTimes(1)
  })

  test.each(['ends', 'fails'])('one that %s while it is read ahead is left alone and unlocked', async (how) => {
    const cancel = vi.spyOn(ReadableStreamDefaultReader.prototype, 'cancel')
    onTestFinished(() => cancel.mockRestore())
    const response = new Response(new ReadableStream<Uint8Array>({
      start(controller) {
        controller.enqueue(new Uint8Array(1))
      },
      pull(controller) {
        if (how === 'ends')
          controller.close()
        else
          controller.error(new Error('no more'))
      },
    }, { highWaterMark: 0 }))
    const streams = new StreamSourceRegistry()
    const [read] = await Promise.allSettled([materializeHostTypes(response, '__iso4_ht_', streams)])
    expect(read.status).toBe(how === 'ends' ? 'fulfilled' : 'rejected')
    streams.releaseAll()
    expect(cancel).not.toHaveBeenCalled()
    expect(response.body!.locked).toBe(false)
  })

  test('one taken off the list is left alone', () => {
    const streams = new StreamSourceRegistry()
    const { reader, cancel } = body()
    streams.beginProbe(reader)
    streams.endProbe(reader)
    streams.releaseAll()
    expect(cancel).not.toHaveBeenCalled()
  })

  test('a registered one is cancelled once', () => {
    const streams = new StreamSourceRegistry()
    const { reader, cancel } = body()
    streams.beginProbe(reader)
    const id = streams.register(reader, [])
    expect(streams.takeNewIds()).toEqual([id])
    expect(streams.sources.get(id)?.reader).toBe(reader)
    streams.releaseAll()
    expect(cancel).toHaveBeenCalledTimes(1)
  })

  test('one that comes after the run is over is cancelled at once and never listed', () => {
    const streams = new StreamSourceRegistry()
    streams.releaseAll()
    const { reader, cancel } = body()
    streams.beginProbe(reader)
    expect(cancel).toHaveBeenCalledTimes(1)
    streams.register(reader, [new Uint8Array(1)])
    expect(streams.takeNewIds()).toEqual([])
    expect(streams.sources.size).toBe(0)
  })
})
