import { readByte } from "stdin";

function readInput() {
  let out = "";
  for (let byte = readByte(); byte !== -1; byte = readByte()) {
    out += String.fromCharCode(byte);
  }
  return out;
}

export function topThreeProduct(input) {
  const arr = Object.entries(
    input
      .split("\n")
      .map(Number)
      .reduce((acc, e) => {
        acc[e] ? (acc[e] = acc[e] + 1) : (acc[e] = 1);
        return acc;
      }, {}),
  ).sort((a, b) => b[1] - a[1]);

  return arr[0][0] * arr[1][0] * arr[2][0];
}

print(topThreeProduct(readInput()));
