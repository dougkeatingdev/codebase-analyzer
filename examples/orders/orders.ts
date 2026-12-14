import { discounted as net } from "./index";

export function checkout(price: number) {
  return net(price, 15);
}
export function quote(price: number) {
  return net(price, 10);
}
