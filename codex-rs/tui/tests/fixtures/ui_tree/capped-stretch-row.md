# Input

```json
{
  "type": "row",
  "props": {
    "gap": 1
  },
  "children": [
    {
      "type": "text",
      "props": {
        "maxLines": 2
      },
      "children": [
        {
          "type": "row",
          "props": {
            "gap": 1
          },
          "children": [
            {
              "type": "text",
              "children": [
                "A\nB\nC"
              ]
            },
            {
              "type": "col",
              "props": {
                "gap": 0
              },
              "children": [
                {
                  "type": "text",
                  "children": [
                    "Top"
                  ]
                },
                {
                  "type": "spacer"
                },
                {
                  "type": "text",
                  "children": [
                    "End"
                  ]
                }
              ]
            }
          ]
        }
      ]
    },
    {
      "type": "spacer"
    },
    {
      "type": "text",
      "children": [
        "!"
      ]
    }
  ]
}
```

# Render(12,4) @ 4d8f0fce5ecb3765c8214300d630b959b3e586538e47fb1fc7b0ee0f36887b0e

```
A Top      !
B…
```
