import {
  type DitherSeed,
  type PixelBuffer,
  backingSize,
  createPixelBuffer,
  paintColumn,
  resample,
} from "@/lib/dither";
import { useEffect, useRef, useState } from "react";

interface DitherAreaProps {
  readonly values: readonly number[];
  readonly seed: DitherSeed;
  readonly height: number;
  readonly ariaLabel: string;
  readonly bloom?: boolean;
  readonly className?: string;
}

const REFRESH_MS = 300;

/** Canvas dithered area chart rendering the dither-kit look: a half-resolution
 * backing canvas painted with Bayer-ordered dithering, upscaled `pixelated`,
 * plus a blurred bloom layer blended additively. Repaints on resize and when
 * the series changes; hover lifts the fill brightness. */
export function DitherArea({
  values,
  seed,
  height,
  ariaLabel,
  bloom = true,
  className,
}: DitherAreaProps) {
  const hostRef = useRef<HTMLDivElement>(null);
  const paintRef = useRef<HTMLCanvasElement>(null);
  const bloomRef = useRef<HTMLCanvasElement>(null);
  const [hover, setHover] = useState(false);
  const [intensity, setIntensity] = useState(0);
  const intensityRef = useRef(intensity);
  const drawRef = useRef<(() => void) | null>(null);
  const bufferRef = useRef<{ sink: CanvasRenderingContext2D; buffer: PixelBuffer | null } | null>(
    null,
  );
  const intensityMountedRef = useRef(false);

  useEffect(() => {
    if (!hover) {
      setIntensity(0);
      return;
    }
    setIntensity(1);
    const timer = window.setTimeout(() => setIntensity(0.4), REFRESH_MS);
    return () => window.clearTimeout(timer);
  }, [hover]);

  useEffect(() => {
    const host = hostRef.current;
    const paint = paintRef.current;
    const bloomCanvas = bloomRef.current;
    if (!host || !paint) return;

    const draw = () => {
      const width = host.clientWidth;
      const { cols, rows } = backingSize(width, height);
      if (paint.width !== cols || paint.height !== rows) {
        paint.width = cols;
        paint.height = rows;
      }
      if (bloomCanvas && (bloomCanvas.width !== cols || bloomCanvas.height !== rows)) {
        bloomCanvas.width = cols;
        bloomCanvas.height = rows;
      }
      const sink = paint.getContext("2d");
      const bloomSink = bloomCanvas?.getContext("2d");
      if (cols < 2 || values.length < 2) {
        sink?.clearRect(0, 0, cols, rows);
        bloomSink?.clearRect(0, 0, cols, rows);
        return;
      }

      const max = Math.max(1, ...values);
      const fractions = values.map((value) => value / max);
      const columns = resample(fractions, cols);
      const floor = rows - 1;
      if (!sink) return;
      let cached = bufferRef.current;
      if (
        !cached ||
        cached.sink !== sink ||
        (cached.buffer !== null && (cached.buffer.width !== cols || cached.buffer.height !== rows))
      ) {
        cached = { sink, buffer: createPixelBuffer(sink, cols, rows) };
        bufferRef.current = cached;
      }
      const buffer = cached.buffer;
      if (buffer) buffer.clear();
      else sink.clearRect(0, 0, cols, rows);
      const currentIntensity = intensityRef.current;
      for (let col = 0; col < cols; col += 1) {
        const depth = Math.round(columns[col] * (floor - 1));
        paintColumn(sink, col, floor - depth, floor, seed, { intensity: currentIntensity }, buffer);
      }
      if (buffer) buffer.flush(sink);
      if (bloomSink) {
        bloomSink.clearRect(0, 0, cols, rows);
        if (typeof bloomSink.drawImage === "function") bloomSink.drawImage(paint, 0, 0);
      }
    };

    drawRef.current = draw;
    draw();
    const observer = new ResizeObserver(draw);
    observer.observe(host);
    return () => {
      if (drawRef.current === draw) drawRef.current = null;
      observer.disconnect();
    };
  }, [values, seed, height, bloom]);

  useEffect(() => {
    intensityRef.current = intensity;
    if (!intensityMountedRef.current) {
      intensityMountedRef.current = true;
      return;
    }
    drawRef.current?.();
  }, [intensity]);

  return (
    <div
      ref={hostRef}
      className={className}
      style={{ position: "relative", height }}
      role="img"
      aria-label={ariaLabel}
      onMouseEnter={() => setHover(true)}
      onMouseLeave={() => setHover(false)}
    >
      <canvas ref={paintRef} style={canvasStyle} />
      {bloom ? <canvas ref={bloomRef} style={{ ...canvasStyle, ...bloomStyle }} /> : null}
    </div>
  );
}

const canvasStyle: React.CSSProperties = {
  width: "100%",
  height: "100%",
  display: "block",
  imageRendering: "pixelated",
};

const bloomStyle: React.CSSProperties = {
  position: "absolute",
  inset: 0,
  filter: "blur(6px)",
  mixBlendMode: "plus-lighter",
  opacity: 0.5,
  pointerEvents: "none",
};
