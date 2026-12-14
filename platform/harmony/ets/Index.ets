// Copyright © The Daybrite Project
// SPDX-License-Identifier: MPL-2.0

// day-piece-gpu-surface: the HarmonyOS half of the piece. The ArkUI C node API has no surface
// node kind, so the surface is an XComponent built here into a BuilderNode and handed to Day as a
// FrameNode, as day-piece-camera does. Its controller reports the surface's id and size as they
// change, and the component reports touches, keys and focus; everything goes back through
// `pieceEvent`, whose `num` names the report (src/lib-arkui.rs `code`). The Rust side makes the
// OHNativeWindow and drives the renderer.
//
// Day owns layout and sets this node's position and size through the ArkUI C API, so nothing
// here sizes itself.

import { BuilderNode, FrameNode, UIContext, display } from '@kit.ArkUI';
import nativeEntry from 'libentry.so';
import { DayPieceModule } from '../DayPiece';

// src/lib-arkui.rs `code`.
const SURFACE: number = 1;
const GONE: number = 2;
const TOUCH: number = 3;
const KEY: number = 4;
const FOCUS: number = 5;

function density(): number {
  try {
    return display.getDefaultDisplaySync().densityPixels;
  } catch (e) {
    return 1;
  }
}

class DayGpuController extends XComponentController {
  id: number = 0;

  onSurfaceCreated(surfaceId: string): void {
    // The size arrives with onSurfaceChanged, which always follows.
  }

  onSurfaceChanged(surfaceId: string, rect: SurfaceRect): void {
    nativeEntry.pieceEvent(this.id,
      `${surfaceId} ${rect.surfaceWidth} ${rect.surfaceHeight} ${density()}`, SURFACE);
  }

  onSurfaceDestroyed(surfaceId: string): void {
    nativeEntry.pieceEvent(this.id, '', GONE);
  }
}

class DayGpuParams {
  id: number = 0;
  controller: DayGpuController = new DayGpuController();
}

function touchPhase(type: TouchType): number {
  switch (type) {
    case TouchType.Down:
      return 0;
    case TouchType.Move:
      return 1;
    case TouchType.Up:
      return 2;
    default:
      return 3;
  }
}

@Builder
function dayGpuBuilder(params: DayGpuParams) {
  XComponent({
    id: `day-gpu-${params.id}`,
    type: XComponentType.SURFACE,
    controller: params.controller
  })
    .key(`day-gpu-${params.id}`)
    .focusable(true)
    .onTouch((event: TouchEvent) => {
      if (event.type === TouchType.Down) {
        focusControl.requestFocus(`day-gpu-${params.id}`);
      }
      const phase: number = touchPhase(event.type);
      for (const t of event.changedTouches) {
        nativeEntry.pieceEvent(params.id, `${phase} ${t.id} ${t.x} ${t.y}`, TOUCH);
      }
      event.stopPropagation();
    })
    .onKeyEvent((event: KeyEvent) => {
      const pressed: number = event.type === KeyType.Down ? 1 : 0;
      nativeEntry.pieceEvent(params.id, `${event.keyCode} ${pressed}`, KEY);
      return true;
    })
    .onFocus(() => {
      nativeEntry.pieceEvent(params.id, '1', FOCUS);
    })
    .onBlur(() => {
      nativeEntry.pieceEvent(params.id, '0', FOCUS);
    })
}

class DayGpuInstance {
  node: BuilderNode<[DayGpuParams]>;

  constructor(node: BuilderNode<[DayGpuParams]>) {
    this.node = node;
  }
}

const instances: Map<number, DayGpuInstance> = new Map();

function make(ui: UIContext, id: number, props: string): FrameNode | undefined {
  const params: DayGpuParams = new DayGpuParams();
  params.id = id;
  params.controller.id = id;
  const node: BuilderNode<[DayGpuParams]> = new BuilderNode(ui);
  node.build(wrapBuilder<[DayGpuParams]>(dayGpuBuilder), params);
  const frame: FrameNode | null = node.getFrameNode();
  if (frame === null) {
    return undefined;
  }
  instances.set(id, new DayGpuInstance(node));
  return frame;
}

// The renderer is driven from Rust: no command reaches this side.
function update(id: number, cmd: string, arg: string): void {
}

function dispose(id: number): void {
  const live: DayGpuInstance | undefined = instances.get(id);
  if (live !== undefined) {
    instances.delete(id);
    live.node.dispose();
  }
}

export const dayPiece: DayPieceModule = {
  kind: 'dev.daybrite.gpusurface',
  make: make,
  update: update,
  dispose: dispose
};
