import { useEffect, useState } from 'react';
import type { SmelterOptions } from '../compositor/compositor';
import Smelter from '../compositor/compositor';

export function useSmelter(options?: SmelterOptions): Smelter | undefined {
  const [smelter, setSmelter] = useState<Smelter>();

  // Depend on primitive values only, `options` (or `options.framerate`) is often an object
  // literal that is recreated on every render.
  const framerate = options?.framerate;
  const framerateNum = typeof framerate === 'number' ? framerate : framerate?.num;
  const framerateDen = typeof framerate === 'number' ? undefined : framerate?.den;

  useEffect(() => {
    const smelter = new Smelter({
      framerate:
        framerateNum === undefined || framerateDen === undefined
          ? framerateNum
          : { num: framerateNum, den: framerateDen },
    });

    let cancel = false;
    const promise = (async () => {
      await smelter.init();
      await smelter.start();
      if (!cancel) {
        setSmelter(smelter);
      }
    })();

    return () => {
      cancel = true;
      void (async () => {
        await promise.catch(() => {});
        await smelter.terminate();
      })();
    };
  }, [framerateNum, framerateDen]);
  return smelter;
}
