# Input

```json
{
  "type": "col",
  "props": {
    "gap": 0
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
            "Left"
          ]
        },
        {
          "type": "spacer"
        },
        {
          "type": "text",
          "children": [
            "B"
          ]
        }
      ]
    },
    {
      "type": "row",
      "props": {
        "gap": 1
      },
      "children": [
        {
          "type": "text",
          "children": [
            "C"
          ]
        },
        {
          "type": "spacer"
        },
        {
          "type": "text",
          "children": [
            "D"
          ]
        }
      ]
    }
  ]
}
```

# Render(20,3) @ a8f05750563bf2e6c053ffe9a575d256397f360ccf717051d666da2e507dfc07

```
Left               B
C                  D
```

# Render(8,3) tight @ 7d28e439d947e4968bd4e80704f350a23bcc9346493dc4f0ef133ea656fa0d00

```
Left   B
C      D
```
