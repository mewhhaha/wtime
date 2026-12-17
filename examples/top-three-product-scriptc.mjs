import { readFileSync } from "node:fs";

function topThreeProduct(input) {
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

console.log(String(topThreeProduct(readFileSync(0, "utf8"))));
