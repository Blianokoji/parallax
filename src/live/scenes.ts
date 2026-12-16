// OWNER: Neon. Contract (see vault/Spec.md#Seams). Stub until ticket 05 lands.
export interface SceneMeta {
  id: string;
  name: string;
  description: string;
}

export const SCENES: SceneMeta[] = [];

export interface SceneHandle {
  dispose(): void;
}

export function mountScene(canvas: HTMLCanvasElement, id: string): SceneHandle {
  void canvas;
  void id;
  return { dispose() {} };
}
