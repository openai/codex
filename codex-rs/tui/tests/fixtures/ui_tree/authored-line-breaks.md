# Input

```json
{
  "type": "col",
  "props": {
    "gap": 1
  },
  "children": [
    {
      "type": "text",
      "children": [
        {
          "type": "bold",
          "children": [
            "Bold label"
          ]
        },
        "\n",
        "Instruction on its own line."
      ]
    },
    {
      "type": "box",
      "props": {
        "gap": 0
      },
      "children": [
        "Plain first line\nSecond line"
      ]
    },
    {
      "type": "text",
      "children": [
        "Spaces   collapse\r\n  but line breaks stay."
      ]
    },
    {
      "type": "text",
      "props": {
        "preserveWhitespace": true
      },
      "children": [
        "Preserved  spaces\n    and indentation"
      ]
    },
    {
      "type": "text",
      "props": {
        "maxLines": 1
      },
      "children": [
        "Clamped at this authored line\nSecond line stays hidden"
      ]
    }
  ]
}
```

# Render(34,14) @ e8653da920a0d22f259824303614d6d4f3a5b562209f7ef6a5f1c793595b568e

```
Bold label
Instruction on its own line.

Plain first line
Second line

Spaces collapse
but line breaks stay.

Preserved  spaces
    and indentation

Clamped at this authored line…
```

## Styles

```
[
  {"at": [0, 0], "text": "Bold label", "modifiers": ["BOLD"]}
]
```
