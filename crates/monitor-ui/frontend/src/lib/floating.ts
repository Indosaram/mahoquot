export interface RectLike {
  readonly top: number;
  readonly bottom: number;
  readonly left: number;
  readonly right: number;
  readonly width: number;
  readonly height: number;
}

export interface SizeLike {
  readonly width: number;
  readonly height: number;
}

export interface ViewportLike {
  readonly width: number;
  readonly height: number;
}

export interface FloatingPosition {
  readonly top: number;
  readonly left: number;
  readonly visible: boolean;
}

const ANCHOR_GAP = 6;
const EDGE_GAP = 8;

export const computeAnchoredPosition = (
  trigger: RectLike,
  panel: SizeLike,
  viewport: ViewportLike,
  align: "start" | "end",
): FloatingPosition => {
  const hasLayout = trigger.width > 0 || trigger.height > 0;
  if (
    hasLayout &&
    (trigger.bottom < 0 ||
      trigger.top > viewport.height ||
      trigger.right < 0 ||
      trigger.left > viewport.width)
  ) {
    return { top: 0, left: 0, visible: false };
  }

  const preferredLeft = align === "end" ? trigger.right - panel.width : trigger.left;
  const maxLeft = Math.max(EDGE_GAP, viewport.width - panel.width - EDGE_GAP);
  const left = Math.max(EDGE_GAP, Math.min(preferredLeft, maxLeft));

  const belowTop = trigger.bottom + ANCHOR_GAP;
  const fitsBelow = belowTop + panel.height <= viewport.height - EDGE_GAP;
  const aboveTop = trigger.top - ANCHOR_GAP - panel.height;
  const fitsAbove = aboveTop >= EDGE_GAP;
  const maxTop = Math.max(EDGE_GAP, viewport.height - panel.height - EDGE_GAP);
  const top = fitsBelow
    ? belowTop
    : fitsAbove
      ? aboveTop
      : Math.max(EDGE_GAP, Math.min(belowTop, maxTop));

  return { top, left, visible: true };
};
